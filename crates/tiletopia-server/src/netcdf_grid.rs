use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;

use netcdf_reader::{
    NcAttrValue, NcDimension, NcFile, NcGroup, NcOpenOptions, NcSliceInfo, NcSliceInfoElem, NcType,
    NcVariable,
};
use rayon::prelude::*;
use tiletopia_core::crs::{CfAttributeValue, Coord3D, CrsDef, Route, Transformer};
use tiletopia_core::spatial::{WGS84_A, enu_to_ecef_matrix};
use tiletopia_core::voxel_tiler::{
    NO_DATA, VoxelLayout, VoxelProperty, VoxelShape, longitude_width,
};
use tiletopia_ingest::crs_detect::parse_crs_definition;

use crate::db::ModelPlacement;
use crate::voxels::VoxelOptions;

// CesiumJS binds one 3D texture per property, and WebGL 2 guarantees 16 texture units
const MOST_PROPERTIES: usize = 8;
const MOST_AXIS_CELLS: u64 = 65_536;
// each voxel of a slice has a 4 byte source cell index in memory
const MOST_VOXELS_PER_SLICE: usize = 32 << 20;
// marks a voxel that is off the source grid
const OFF_GRID: u32 = u32::MAX;
const MOST_CELLS_PER_READ: usize = 4 << 20;
const MOST_CHUNK_BYTES: usize = 128 << 20;
// the heights of a pressure level differ from column to column, so its edges cross the even slices
const SLICES_PER_PRESSURE_LAYER: f64 = 4.0;
// uneven levels are resampled to even heights, and this is the most even slices they get
const MOST_RESAMPLED_SLICES: usize = 512;
const DEGREES_IN_TURN: f64 = 360.0;
// the radius in the US Standard Atmosphere's relation of geopotential to geometric height
const GEOPOTENTIAL_EARTH_RADIUS_METRES: f64 = 6_356_766.0;
const STANDARD_GRAVITY: f64 = 9.80665;

#[derive(Debug, Clone, PartialEq)]
enum Role {
    Longitude,
    Latitude,
    ProjectedX { metres_per_unit: f64 },
    ProjectedY { metres_per_unit: f64 },
    Height { metres_up_per_unit: f64 },
    Pressure,
    Time,
    Other { described: String },
}

fn attribute_text(variable: &NcVariable, name: &str) -> Option<String> {
    variable.attribute(name)?.value.as_string()
}

fn metres_per_unit(units: &str) -> Option<f64> {
    match units.trim().to_ascii_lowercase().as_str() {
        "m" | "metre" | "metres" | "meter" | "meters" => Some(1.0),
        "km" | "kilometre" | "kilometres" | "kilometer" | "kilometers" => Some(1000.0),
        "cm" | "centimetre" | "centimetres" | "centimeter" | "centimeters" => Some(0.01),
        "ft" | "foot" | "feet" => Some(0.3048),
        _ => None,
    }
}

fn coordinate_role(coordinate: &NcVariable) -> Role {
    let lowercase = |attribute: &str| {
        attribute_text(coordinate, attribute)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    };
    let name = coordinate.name().to_ascii_lowercase();
    let standard_name = lowercase("standard_name");
    let units = lowercase("units");
    let axis = lowercase("axis");
    let other = || Role::Other {
        described: format!("{} in {units:?}", coordinate.name()),
    };

    // climatologies number their months with no reference date
    if standard_name == "time"
        || units.contains(" since ")
        || matches!(name.as_str(), "time" | "month")
    {
        return Role::Time;
    }
    // cf conventions sections 4.1 and 4.2 list these spellings
    match units.as_str() {
        "degrees_north" | "degree_north" | "degree_n" | "degrees_n" | "degreen" | "degreesn" => {
            return Role::Latitude;
        }
        "degrees_east" | "degree_east" | "degree_e" | "degrees_e" | "degreee" | "degreese" => {
            return Role::Longitude;
        }
        "pa" | "hpa" | "kpa" | "mb" | "mbar" | "millibar" | "millibars" | "dbar" => {
            return Role::Pressure;
        }
        _ => {}
    }
    match standard_name.as_str() {
        "latitude" => return Role::Latitude,
        "longitude" => return Role::Longitude,
        _ => {}
    }
    match (standard_name.as_str(), name.as_str()) {
        ("", "lat" | "latitude") => return Role::Latitude,
        ("", "lon" | "longitude") => return Role::Longitude,
        _ => {}
    }

    let Some(metres_per_unit) = metres_per_unit(&units) else {
        return other();
    };
    if standard_name == "projection_x_coordinate" || axis == "x" || name == "x" {
        return Role::ProjectedX { metres_per_unit };
    }
    if standard_name == "projection_y_coordinate" || axis == "y" || name == "y" {
        return Role::ProjectedY { metres_per_unit };
    }
    let runs_down = match lowercase("positive").as_str() {
        "down" => true,
        "up" => false,
        _ => standard_name.contains("depth") || name.contains("depth"),
    };
    Role::Height {
        metres_up_per_unit: if runs_down {
            -metres_per_unit
        } else {
            metres_per_unit
        },
    }
}

fn is_number(dtype: &NcType) -> bool {
    matches!(
        dtype,
        NcType::Byte
            | NcType::Short
            | NcType::Int
            | NcType::Float
            | NcType::Double
            | NcType::UByte
            | NcType::UShort
            | NcType::UInt
            | NcType::Int64
            | NcType::UInt64
    )
}

#[derive(Debug, Clone)]
struct GridVariable {
    name: String,
    dimensions: Vec<NcDimension>,
    x: usize,
    y: usize,
    vertical: usize,
    time: Option<usize>,
}

impl GridVariable {
    fn new(root: &NcGroup, variable: &NcVariable) -> Result<Self, String> {
        let described = || {
            let dimensions: Vec<&str> = variable
                .dimensions()
                .iter()
                .map(|dimension| dimension.name.as_str())
                .collect();
            format!("{} ({})", variable.name(), dimensions.join(", "))
        };
        if !is_number(variable.dtype()) {
            return Err(format!("{} is not a number per cell", described()));
        }
        let (mut x, mut y, mut vertical, mut time) = (None, None, None, None);
        let mut others = Vec::new();
        for (position, dimension) in variable.dimensions().iter().enumerate() {
            let Some(coordinate) = root.coordinate_variable(&dimension.name) else {
                if dimension.size != 1 {
                    others.push(format!("{} with no coordinate variable", dimension.name));
                }
                continue;
            };
            let axis = match coordinate_role(coordinate) {
                Role::Longitude | Role::ProjectedX { .. } => &mut x,
                Role::Latitude | Role::ProjectedY { .. } => &mut y,
                Role::Height { .. } | Role::Pressure => &mut vertical,
                Role::Time => &mut time,
                Role::Other { described } => {
                    if dimension.size != 1 {
                        others.push(described);
                    }
                    continue;
                }
            };
            if axis.replace(position).is_some() {
                return Err(format!("{} has two axes of one kind", described()));
            }
        }
        let (Some(x), Some(y)) = (x, y) else {
            return Err(format!(
                "{} has no pair of longitude and latitude, or x and y, coordinate variables",
                described()
            ));
        };
        let vertical = vertical
            .filter(|&vertical| variable.dimensions()[vertical].size > 1)
            .ok_or_else(|| {
                let found = match others.as_slice() {
                    [] => String::new(),
                    others => format!(", its other dimensions are {}", others.join(", ")),
                };
                format!(
                    "{} has no vertical axis: voxels need two or more levels of height, depth or \
                     pressure{found}",
                    described()
                )
            })?;
        if !others.is_empty() {
            return Err(format!(
                "{} has a dimension that is no place or time: {}",
                described(),
                others.join(", ")
            ));
        }
        Ok(Self {
            name: variable.name().to_string(),
            dimensions: variable.dimensions().to_vec(),
            x,
            y,
            vertical,
            time,
        })
    }

    fn grid(&self) -> [&str; 3] {
        [self.x, self.y, self.vertical].map(|position| self.dimensions[position].name.as_str())
    }
}

#[derive(Debug, Clone)]
struct Axis {
    edges: Vec<f64>,
    source_indices: Vec<usize>,
}

impl Axis {
    fn new(name: &str, centers: Vec<f64>) -> Result<Self, String> {
        if centers.iter().any(|center| !center.is_finite()) {
            return Err(format!("coordinate {name} has a missing value"));
        }
        if centers.len() < 2 {
            return Err(format!("coordinate {name} has one value, and needs two"));
        }
        let ascends = centers.windows(2).all(|pair| pair[0] < pair[1]);
        let descends = centers.windows(2).all(|pair| pair[0] > pair[1]);
        if !ascends && !descends {
            return Err(format!("coordinate {name} does not run in one direction"));
        }
        let mut source_indices: Vec<usize> = (0..centers.len()).collect();
        let mut ascending = centers;
        if descends {
            source_indices.reverse();
            ascending.reverse();
        }
        let last = ascending.len() - 1;
        let mut edges = Vec::with_capacity(ascending.len() + 1);
        edges.push(ascending[0] - (ascending[1] - ascending[0]) / 2.0);
        edges.extend(ascending.windows(2).map(|pair| (pair[0] + pair[1]) / 2.0));
        edges.push(ascending[last] + (ascending[last] - ascending[last - 1]) / 2.0);
        Ok(Self {
            edges,
            source_indices,
        })
    }

    fn first_edge(&self) -> f64 {
        self.edges[0]
    }

    fn last_edge(&self) -> f64 {
        self.edges[self.edges.len() - 1]
    }

    fn center(&self) -> f64 {
        (self.first_edge() + self.last_edge()) / 2.0
    }

    fn contains(&self, position: f64) -> bool {
        (self.first_edge()..self.last_edge()).contains(&position)
    }

    fn cell_count(&self) -> usize {
        self.source_indices.len()
    }

    fn source_index_at(&self, position: f64) -> usize {
        let edges_at_or_below = self.edges.partition_point(|edge| *edge <= position);
        // rounding can put the center of an outermost voxel just past the edge
        self.source_indices[edges_at_or_below.clamp(1, self.cell_count()) - 1]
    }

    fn source_indices_between(&self, low: f64, high: f64, voxel_count: usize) -> Vec<usize> {
        let size = (high - low) / voxel_count as f64;
        (0..voxel_count)
            .map(|voxel| self.source_index_at(low + (voxel as f64 + 0.5) * size))
            .collect()
    }

    fn is_whole_turn(&self) -> bool {
        let thinnest = self
            .edges
            .windows(2)
            .map(|edge| edge[1] - edge[0])
            .fold(f64::INFINITY, f64::min);
        self.last_edge() - self.first_edge() > DEGREES_IN_TURN - thinnest / 100.0
    }
}

fn unwrapped_longitudes(mut longitudes: Vec<f64>) -> Vec<f64> {
    for index in 1..longitudes.len() {
        let step = longitudes[index] - longitudes[index - 1];
        if step.abs() > DEGREES_IN_TURN / 2.0 {
            longitudes[index] -= DEGREES_IN_TURN * (step / DEGREES_IN_TURN).round();
        }
    }
    longitudes
}

fn wrapped_longitude(longitude: f64) -> f64 {
    (longitude + 180.0).rem_euclid(DEGREES_IN_TURN) - 180.0
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct HeightBounds {
    low: f64,
    high: f64,
}

fn level_bounds(below: Option<f64>, height: f64, above: Option<f64>) -> Option<HeightBounds> {
    let to_low = below.map(|below| (height - below) / 2.0);
    let to_high = above.map(|above| (above - height) / 2.0);
    let bounds = HeightBounds {
        low: height - to_low.or(to_high)?,
        high: height + to_high.or(to_low)?,
    };
    (bounds.low < bounds.high).then_some(bounds)
}

enum Vertical {
    Heights(Vec<HeightBounds>),
    Geopotential {
        variable: GridVariable,
        metres_per_unit: f64,
        raised_by_metres: f64,
    },
}

#[derive(Debug, Clone, Copy)]
struct VerticalExtent {
    minimum: f64,
    maximum: f64,
    slices: usize,
}

enum Horizontal {
    Geographic { longitude: Axis, latitude: Axis },
    Projected { x: Axis, y: Axis, crs: CrsDef },
}

#[derive(Debug, Clone, Copy)]
struct BoxFrame {
    to_earth: [f64; 16],
    center_longitude: f64,
    center_latitude: f64,
    earth_metres_per_x: f64,
    earth_metres_per_y: f64,
}

enum Footprint {
    Region {
        west: f64,
        south: f64,
        east: f64,
        north: f64,
    },
    Box {
        to_earth: [f64; 16],
        half_x: f64,
        half_y: f64,
    },
}

struct VoxelPlane {
    footprint: Footprint,
    columns: usize,
    rows: usize,
}

pub struct NetcdfGrid {
    file: NcFile,
    variables: Vec<GridVariable>,
    time_step: usize,
    horizontal: Horizontal,
    levels: Vec<usize>,
    vertical: Vertical,
    pub properties: Vec<VoxelProperty>,
    pub time: Option<String>,
}

fn coordinate<'a>(root: &'a NcGroup, variable: &GridVariable, position: usize) -> &'a NcVariable {
    root.coordinate_variable(&variable.dimensions[position].name)
        .expect("a role comes from the coordinate variable")
}

fn read_coordinate(file: &NcFile, coordinate: &NcVariable) -> Result<Vec<f64>, String> {
    let name = coordinate.name();
    let size = coordinate.shape().iter().product::<u64>();
    if size > MOST_AXIS_CELLS {
        return Err(format!(
            "coordinate {name} has {size} values, and {MOST_AXIS_CELLS} is the most"
        ));
    }
    Ok(file
        .read_variable_unpacked_masked(name)
        .map_err(|error| format!("coordinate {name}: {error}"))?
        .iter()
        .copied()
        .collect())
}

fn geopotential_metres_per_unit(variable: &NcVariable) -> Option<f64> {
    let lowercase = |attribute: &str| {
        attribute_text(variable, attribute)
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let standard_name = lowercase("standard_name");
    let long_name = lowercase("long_name");
    let is_geopotential = matches!(
        standard_name.as_str(),
        "geopotential" | "geopotential_height"
    ) || (standard_name.is_empty()
        && long_name.contains("geopotential")
        && !long_name.contains("anomaly"));
    if !is_geopotential {
        return None;
    }
    let units: String = lowercase("units")
        .chars()
        .filter(|character| !matches!(character, ' ' | '*' | '^' | '.'))
        .collect();
    match units.as_str() {
        "m2s-2" | "m2/s2" | "j/kg" | "jkg-1" => Some(1.0 / STANDARD_GRAVITY),
        "m" | "gpm" | "metre" | "metres" | "meter" | "meters" => Some(1.0),
        _ => None,
    }
}

fn geometric_height(geopotential_height: f64) -> f64 {
    GEOPOTENTIAL_EARTH_RADIUS_METRES * geopotential_height
        / (GEOPOTENTIAL_EARTH_RADIUS_METRES - geopotential_height)
}

fn vertical_role(root: &NcGroup, variable: &GridVariable) -> Role {
    coordinate_role(coordinate(root, variable, variable.vertical))
}

fn geopotential_on_grid(root: &NcGroup, grid: &GridVariable) -> Option<(GridVariable, f64)> {
    root.variables.iter().find_map(|variable| {
        let metres_per_unit = geopotential_metres_per_unit(variable)?;
        let candidate = GridVariable::new(root, variable).ok()?;
        (candidate.grid() == grid.grid()).then_some((candidate, metres_per_unit))
    })
}

fn chosen_variables(
    root: &NcGroup,
    requested: Option<&[String]>,
) -> Result<Vec<GridVariable>, String> {
    if let Some(names) = requested {
        let variables = names
            .iter()
            .map(|name| {
                let variable = root
                    .variables
                    .iter()
                    .find(|variable| variable.name() == name)
                    .ok_or_else(|| format!("the file has no variable {name}"))?;
                GridVariable::new(root, variable)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let first = variables.first().ok_or("voxel_variables names none")?;
        if let Some(other) = variables
            .iter()
            .find(|variable| variable.grid() != first.grid())
        {
            return Err(format!(
                "{} and {} are on different grids, and one tileset has one grid",
                first.name, other.name
            ));
        }
        return Ok(variables);
    }

    let mut grids: Vec<Vec<GridVariable>> = Vec::new();
    let mut refusals = Vec::new();
    for variable in &root.variables {
        if variable.ndim() < 2 {
            continue;
        }
        match GridVariable::new(root, variable) {
            Ok(variable) => match grids
                .iter_mut()
                .find(|grid| grid[0].grid() == variable.grid())
            {
                Some(grid) => grid.push(variable),
                None => grids.push(vec![variable]),
            },
            Err(refusal) => refusals.push(refusal),
        }
    }
    if grids.is_empty() {
        // a file's bounds variables come with others that say more
        let refusal = refusals
            .iter()
            .find(|refusal| refusal.contains("no vertical axis"))
            .or(refusals.first());
        return Err(refusal.cloned().unwrap_or_else(|| {
            "the root group has no variable with longitude, latitude and a vertical axis".into()
        }));
    }
    let has_heights = |grid: &Vec<GridVariable>| {
        vertical_role(root, &grid[0]) != Role::Pressure
            || geopotential_on_grid(root, &grid[0]).is_some()
    };
    let is_every_grid_without_heights = !grids.iter().any(has_heights);
    let mut largest: Option<Vec<GridVariable>> = None;
    for grid in grids {
        let is_usable = is_every_grid_without_heights || has_heights(&grid);
        if is_usable
            && largest
                .as_ref()
                .is_none_or(|largest| grid.len() > largest.len())
        {
            largest = Some(grid);
        }
    }
    Ok(largest.expect("one grid is usable"))
}

fn step_index(variable: &GridVariable, time_step: usize) -> Result<(), String> {
    let steps = variable
        .time
        .map_or(1, |position| variable.dimensions[position].size);
    if time_step as u64 >= steps {
        return Err(format!(
            "time_step {time_step}: {} has {steps} time steps, counted from 0",
            variable.name
        ));
    }
    Ok(())
}

// reserved in GLSL ES 3.00, and CesiumJS names shader fields after the property ids
const GLSL_WORDS: &str = " attribute const uniform varying layout centroid flat smooth break \
    continue do for while switch case default if else in out inout float int void bool true false \
    invariant discard return mat2 mat3 mat4 vec2 vec3 vec4 ivec2 ivec3 ivec4 bvec2 bvec3 bvec4 \
    uint uvec2 uvec3 uvec4 lowp mediump highp precision sampler2D sampler3D struct coherent \
    volatile restrict readonly writeonly resource noperspective patch sample subroutine common \
    partition active asm class union enum typedef template this goto inline noinline public static \
    extern external interface long short double half fixed unsigned superp input output filter \
    sizeof cast namespace using ";

fn property_id(name: &str, taken: &[VoxelProperty]) -> String {
    let mut id = String::new();
    for character in name.chars() {
        let kept = if character.is_ascii_alphanumeric() {
            character
        } else {
            '_'
        };
        // glsl reserves names with two underscores in a row
        if kept != '_' || !id.ends_with('_') {
            id.push(kept);
        }
    }
    let mut id = id.trim_matches('_').to_string();
    let is_reserved = id.is_empty()
        || GLSL_WORDS.contains(&format!(" {id} "))
        || id.starts_with("gl_")
        || id.starts_with(|first: char| first.is_ascii_digit());
    if is_reserved {
        id = format!("variable_{id}").trim_end_matches('_').to_string();
    }
    let mut unique = id.clone();
    let mut copy = 2;
    while taken.iter().any(|property| property.id == unique) {
        unique = format!("{id}_{copy}");
        copy += 1;
    }
    unique
}

fn description(variable: &NcVariable) -> Option<String> {
    let title =
        attribute_text(variable, "long_name").or_else(|| attribute_text(variable, "standard_name"));
    match (title, attribute_text(variable, "units")) {
        (Some(title), Some(units)) => Some(format!("{title} ({units})")),
        (Some(text), None) | (None, Some(text)) => Some(text),
        (None, None) => None,
    }
}

fn cf_attributes(variable: &NcVariable) -> BTreeMap<String, CfAttributeValue> {
    variable
        .attributes()
        .iter()
        .filter_map(|attribute| {
            let value = match &attribute.value {
                NcAttrValue::Chars(_) | NcAttrValue::Strings(_) => {
                    CfAttributeValue::Text(attribute.value.as_string()?)
                }
                number => CfAttributeValue::Numbers(number.as_f64_vec()?),
            };
            Some((attribute.name.clone(), value))
        })
        .collect()
}

fn file_crs(root: &NcGroup, variable: &GridVariable) -> Result<Option<CrsDef>, String> {
    let named = root
        .variable(&variable.name)
        .and_then(|variable| attribute_text(variable, "grid_mapping"))
        .and_then(|name| root.variable(name.trim()));
    named
        .map(|grid_mapping| {
            CrsDef::from_cf_grid_mapping(&cf_attributes(grid_mapping))
                .map_err(|error| format!("grid mapping {}: {error}", grid_mapping.name()))
        })
        .transpose()
}

fn azimuthal_crs_around(longitude: f64, latitude: f64, x: f64, y: f64) -> CrsDef {
    CrsDef::Proj(format!(
        "+proj=aeqd +lat_0={latitude} +lon_0={longitude} +x_0={x} +y_0={y} +datum=WGS84 +units=m \
         +type=crs"
    ))
}

fn metres_per_unit_of(crs: &CrsDef) -> Result<f64, String> {
    crs.axis_units()
        .map_err(|error| error.to_string())?
        .metres_per_projected_unit
        .ok_or_else(|| "the crs of x and y coordinates must be a projected one".to_string())
}

struct ToGrid {
    route: Route,
    metres_per_unit: f64,
}

impl ToGrid {
    fn new(crs: &CrsDef) -> Result<Self, String> {
        Ok(Self {
            route: Transformer::new(CrsDef::Epsg(4326), crs.clone())
                .route()
                .map_err(|error| error.to_string())?,
            metres_per_unit: metres_per_unit_of(crs)?,
        })
    }

    fn at(&self, longitude: f64, latitude: f64) -> Option<(f64, f64)> {
        let place = Coord3D {
            x: longitude,
            y: latitude,
            z: 0.0,
        };
        let Coord3D { x, y, .. } = self.route.apply(place).ok()?;
        Some((x * self.metres_per_unit, y * self.metres_per_unit))
    }
}

impl BoxFrame {
    fn in_crs(crs: &CrsDef, center_x: f64, center_y: f64) -> Result<Self, String> {
        const STEP_METRES: f64 = 10.0;
        let metres_per_unit = metres_per_unit_of(crs)?;
        let transformed = |target_epsg: u32, x: f64, y: f64| {
            Transformer::new(crs.clone(), CrsDef::Epsg(target_epsg))
                .transform(Coord3D {
                    x: x / metres_per_unit,
                    y: y / metres_per_unit,
                    z: 0.0,
                })
                .map(|Coord3D { x, y, z }| [x, y, z])
                .map_err(|error| error.to_string())
        };
        let [longitude, latitude, _] = transformed(4326, center_x, center_y)?;
        let frame = enu_to_ecef_matrix(latitude.to_radians(), longitude.to_radians(), 0.0);
        let earth_per_metre = |x: f64, y: f64| -> Result<[f64; 3], String> {
            let ahead = transformed(4978, center_x + x, center_y + y)?;
            let behind = transformed(4978, center_x - x, center_y - y)?;
            Ok([0, 1, 2].map(|axis| (ahead[axis] - behind[axis]) / (2.0 * STEP_METRES)))
        };
        let along_x = earth_per_metre(STEP_METRES, 0.0)?;
        let along_y = earth_per_metre(0.0, STEP_METRES)?;
        let earth_metres_per_x = length(along_x);
        let x_axis = along_x.map(|component| component / earth_metres_per_x);
        let up = [frame[8], frame[9], frame[10]];
        let y_axis = [
            up[1] * x_axis[2] - up[2] * x_axis[1],
            up[2] * x_axis[0] - up[0] * x_axis[2],
            up[0] * x_axis[1] - up[1] * x_axis[0],
        ];
        let mut to_earth = frame;
        to_earth[..3].copy_from_slice(&x_axis);
        to_earth[4..7].copy_from_slice(&y_axis);
        Ok(Self {
            to_earth,
            center_longitude: longitude,
            center_latitude: latitude,
            earth_metres_per_x,
            earth_metres_per_y: length(along_y),
        })
    }
}

fn length(vector: [f64; 3]) -> f64 {
    vector
        .iter()
        .map(|component| component * component)
        .sum::<f64>()
        .sqrt()
}

fn wrapped_longitudes(west: f64, east: f64) -> (f64, f64) {
    let east = wrapped_longitude(east);
    // an eastern edge on the antimeridian wraps to -180
    (
        wrapped_longitude(west),
        if east == -180.0 { 180.0 } else { east },
    )
}

fn curved_plane(
    crs: &CrsDef,
    x_axis: &Axis,
    y_axis: &Axis,
    frame: &BoxFrame,
) -> Result<VoxelPlane, String> {
    let to_grid = ToGrid::new(crs)?;
    let is_on_grid = |(x, y): (f64, f64)| x_axis.contains(x) && y_axis.contains(y);
    if [-90.0, 90.0]
        .into_iter()
        .filter_map(|latitude| to_grid.at(0.0, latitude))
        .any(is_on_grid)
    {
        return Err(
            "the projected grid has a pole on it: put the data on a longitude and latitude grid"
                .to_string(),
        );
    }
    let to_place = Transformer::new(crs.clone(), CrsDef::Epsg(4326))
        .route()
        .map_err(|error| error.to_string())?;
    let sides = [x_axis.first_edge(), x_axis.last_edge()]
        .into_iter()
        .flat_map(|x| y_axis.edges.iter().map(move |&y| (x, y)));
    let ends = [y_axis.first_edge(), y_axis.last_edge()]
        .into_iter()
        .flat_map(|y| x_axis.edges.iter().map(move |&x| (x, y)));
    let (mut west, mut south) = (f64::INFINITY, f64::INFINITY);
    let (mut east, mut north) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (x, y) in sides.chain(ends) {
        let place = to_place
            .apply(Coord3D {
                x: x / to_grid.metres_per_unit,
                y: y / to_grid.metres_per_unit,
                z: 0.0,
            })
            .map_err(|error| error.to_string())?;
        let longitude =
            frame.center_longitude + wrapped_longitude(place.x - frame.center_longitude);
        west = west.min(longitude);
        east = east.max(longitude);
        south = south.min(place.y);
        north = north.max(place.y);
    }

    let cell_x = (x_axis.last_edge() - x_axis.first_edge()) * frame.earth_metres_per_x
        / x_axis.cell_count() as f64;
    let cell_y = (y_axis.last_edge() - y_axis.first_edge()) * frame.earth_metres_per_y
        / y_axis.cell_count() as f64;
    let parallel_radius = WGS84_A * frame.center_latitude.to_radians().cos();
    let columns = ((east - west).to_radians() * parallel_radius / cell_x).ceil() as usize;
    let rows = ((north - south).to_radians() * WGS84_A / cell_y).ceil() as usize;
    let (west, east) = wrapped_longitudes(west, east);
    Ok(VoxelPlane {
        footprint: Footprint::Region {
            west,
            south,
            east,
            north,
        },
        columns,
        rows,
    })
}

impl NetcdfGrid {
    pub fn open(
        path: &Path,
        options: &VoxelOptions,
        placement: &ModelPlacement,
    ) -> Result<Self, String> {
        let file = NcFile::open_with_options(
            path,
            NcOpenOptions {
                chunk_cache_bytes: MOST_CHUNK_BYTES,
                max_chunk_bytes: MOST_CHUNK_BYTES,
                ..NcOpenOptions::default()
            },
        )
        .map_err(|error| error.to_string())?;
        let root = file.root_group().map_err(|error| error.to_string())?;

        let mut variables = chosen_variables(root, options.variables.as_deref())?;
        let first = variables[0].clone();
        let vertical_coordinate = coordinate(root, &first, first.vertical);
        let vertical_values = read_coordinate(&file, vertical_coordinate)?;
        let (horizontal, raised_by_metres) = horizontal_axes(&file, root, &first, placement)?;
        let (levels, vertical) = match coordinate_role(vertical_coordinate) {
            Role::Height { metres_up_per_unit } => {
                let heights = vertical_values
                    .iter()
                    .map(|value| value * metres_up_per_unit + raised_by_metres)
                    .collect();
                let axis = Axis::new(vertical_coordinate.name(), heights)?;
                let bounds = axis
                    .edges
                    .windows(2)
                    .map(|edge| HeightBounds {
                        low: edge[0],
                        high: edge[1],
                    })
                    .collect();
                (axis.source_indices, Vertical::Heights(bounds))
            }
            Role::Pressure => {
                let (variable, metres_per_unit) =
                    geopotential_on_grid(root, &first).ok_or_else(|| {
                        format!(
                            "{} is on pressure levels, and the file has no geopotential or \
                             geopotential height on the same levels to give them heights",
                            first.name
                        )
                    })?;
                step_index(&variable, options.time_step)?;
                let mut axis = Axis::new(vertical_coordinate.name(), vertical_values)?;
                axis.source_indices.reverse();
                if options.variables.is_none() && variables.len() > 1 {
                    variables.retain(|other| other.name != variable.name);
                }
                (
                    axis.source_indices,
                    Vertical::Geopotential {
                        variable,
                        metres_per_unit,
                        raised_by_metres,
                    },
                )
            }
            _ => unreachable!("a grid variable's vertical axis is a height or a pressure"),
        };

        if variables.len() > MOST_PROPERTIES {
            let names: Vec<&str> = variables
                .iter()
                .map(|variable| variable.name.as_str())
                .collect();
            return Err(format!(
                "the grid has {} variables and a tileset takes {MOST_PROPERTIES}: name the ones to \
                 tile in the voxel_variables field, from {}",
                names.len(),
                names.join(", ")
            ));
        }
        for variable in &variables {
            step_index(variable, options.time_step)?;
        }
        let time = match first.time {
            None => None,
            Some(position) => {
                let coordinate = coordinate(root, &first, position);
                let value = read_coordinate(&file, coordinate)?[options.time_step];
                let units = attribute_text(coordinate, "units").unwrap_or_default();
                Some(format!("{value} {units}").trim_end().to_string())
            }
        };

        let mut properties: Vec<VoxelProperty> = Vec::new();
        for variable in &variables {
            let id = property_id(&variable.name, &properties);
            properties.push(VoxelProperty {
                id,
                name: variable.name.clone(),
                description: root.variable(&variable.name).and_then(description),
            });
        }
        Ok(Self {
            variables,
            time_step: options.time_step,
            horizontal,
            levels,
            vertical,
            properties,
            time,
            file,
        })
    }

    fn source_axes(&self) -> (&Axis, &Axis) {
        match &self.horizontal {
            Horizontal::Geographic {
                longitude,
                latitude,
            } => (longitude, latitude),
            Horizontal::Projected { x, y, .. } => (x, y),
        }
    }

    pub fn layout(&self, most_values: usize) -> Result<(VoxelLayout, VoxelShape), String> {
        let mut extent = self.vertical_extent()?;
        let height = extent.maximum - extent.minimum;
        let VoxelPlane {
            footprint,
            columns,
            rows,
        } = self.voxel_plane(height / extent.slices as f64)?;
        let layout = loop {
            let layout = VoxelLayout::at_least([columns, rows, extent.slices]);
            let is_within_limits = |layout: &VoxelLayout| {
                let [columns, rows, slices] = layout.finest_voxel_counts();
                let values = [columns, rows, slices]
                    .iter()
                    .fold(self.variables.len(), |product, count| {
                        product.saturating_mul(*count)
                    });
                values <= most_values && columns * rows <= MOST_VOXELS_PER_SLICE
            };
            if let Some(layout) = layout.filter(is_within_limits) {
                break layout;
            }
            if extent.slices == self.levels.len() {
                return Err(format!(
                    "{columns} by {rows} cells on {} levels in {} variables is over what one \
                     upload may tile: {most_values} values, or {MOST_VOXELS_PER_SLICE} cells on a \
                     level",
                    self.levels.len(),
                    self.variables.len()
                ));
            }
            extent.slices = (extent.slices / 2).max(self.levels.len());
        };

        let shape = match footprint {
            Footprint::Region {
                west,
                south,
                east,
                north,
            } => VoxelShape::Region {
                west: west.to_radians(),
                south: south.to_radians(),
                east: east.to_radians(),
                north: north.to_radians(),
                minimum_height: extent.minimum,
                maximum_height: extent.maximum,
            },
            Footprint::Box {
                to_earth,
                half_x,
                half_y,
            } => VoxelShape::Box {
                to_earth,
                half_sizes: [half_x, half_y, height / 2.0],
                center_height: extent.minimum + height / 2.0,
            },
        };
        Ok((layout, shape))
    }

    fn voxel_plane(&self, slice_metres: f64) -> Result<VoxelPlane, String> {
        let (x_axis, y_axis) = self.source_axes();
        let (columns, rows) = (x_axis.cell_count(), y_axis.cell_count());
        let crs = match &self.horizontal {
            Horizontal::Projected { crs, .. } => crs,
            Horizontal::Geographic {
                longitude,
                latitude,
            } => {
                let (west, east) = if longitude.is_whole_turn() {
                    (-180.0, 180.0)
                } else {
                    wrapped_longitudes(longitude.first_edge(), longitude.last_edge())
                };
                return Ok(VoxelPlane {
                    footprint: Footprint::Region {
                        west,
                        south: latitude.first_edge(),
                        east,
                        north: latitude.last_edge(),
                    },
                    columns,
                    rows,
                });
            }
        };

        let frame = BoxFrame::in_crs(crs, x_axis.center(), y_axis.center())?;
        let half_x = (x_axis.last_edge() - x_axis.first_edge()) / 2.0 * frame.earth_metres_per_x;
        let half_y = (y_axis.last_edge() - y_axis.first_edge()) / 2.0 * frame.earth_metres_per_y;
        let corner_drop = (half_x * half_x + half_y * half_y) / (2.0 * WGS84_A);
        if corner_drop <= slice_metres {
            return Ok(VoxelPlane {
                footprint: Footprint::Box {
                    to_earth: frame.to_earth,
                    half_x,
                    half_y,
                },
                columns,
                rows,
            });
        }
        curved_plane(crs, x_axis, y_axis, &frame)
    }

    fn vertical_extent(&self) -> Result<VerticalExtent, String> {
        let (minimum, maximum, slice_metres) = match &self.vertical {
            Vertical::Heights(bounds) => (
                bounds[0].low,
                bounds[bounds.len() - 1].high,
                bounds
                    .iter()
                    .map(|bounds| bounds.high - bounds.low)
                    .fold(f64::INFINITY, f64::min),
            ),
            Vertical::Geopotential { .. } => {
                let (mut minimum, mut maximum) = (f64::INFINITY, f64::NEG_INFINITY);
                let mut thicknesses = vec![(0.0, 0usize); self.levels.len()];
                for rows in self.row_blocks() {
                    self.for_each_level_of_columns(rows, |level, columns| {
                        let (sum, count) = &mut thicknesses[level];
                        for bounds in columns.iter().flatten() {
                            minimum = minimum.min(bounds.low);
                            maximum = maximum.max(bounds.high);
                            *sum += bounds.high - bounds.low;
                            *count += 1;
                        }
                        Ok(())
                    })?;
                }
                let thinnest = thicknesses
                    .iter()
                    .filter(|(_, count)| *count > 0)
                    .map(|(sum, count)| sum / *count as f64)
                    .fold(f64::INFINITY, f64::min);
                (minimum, maximum, thinnest / SLICES_PER_PRESSURE_LAYER)
            }
        };
        if minimum >= maximum {
            return Err("the file has no height for any cell".to_string());
        }
        // a thousandth of a slice is rounding
        let even_slices = ((maximum - minimum) / slice_metres - 1e-3).ceil() as usize;
        Ok(VerticalExtent {
            minimum,
            maximum,
            slices: even_slices
                .min(MOST_RESAMPLED_SLICES)
                .max(self.levels.len()),
        })
    }

    fn row_blocks(&self) -> impl Iterator<Item = Range<usize>> + use<> {
        let (x_axis, y_axis) = self.source_axes();
        let rows = y_axis.cell_count();
        let rows_per_block = (MOST_CELLS_PER_READ / x_axis.cell_count()).max(1);
        (0..rows)
            .step_by(rows_per_block)
            .map(move |start| start..(start + rows_per_block).min(rows))
    }

    fn read_block(
        &self,
        variable: &GridVariable,
        level: usize,
        rows: Range<usize>,
    ) -> Result<Vec<f32>, String> {
        let columns = variable.dimensions[variable.x].size as usize;
        let one = |index: usize| index..index + 1;
        let selections = (0..variable.dimensions.len())
            .map(|position| {
                let range = if position == variable.x {
                    0..columns
                } else if position == variable.y {
                    rows.clone()
                } else if position == variable.vertical {
                    one(self.levels[level])
                } else if Some(position) == variable.time {
                    one(self.time_step)
                } else {
                    one(0)
                };
                NcSliceInfoElem::Slice {
                    start: range.start as u64,
                    end: range.end as u64,
                    step: 1,
                }
            })
            .collect();
        let read = self
            .file
            .read_variable_slice_unpacked_masked(&variable.name, &NcSliceInfo { selections })
            .map_err(|error| format!("{}: {error}", variable.name))?;
        let as_stored = |value: &f64| {
            let value = *value as f32;
            if value.is_finite() { value } else { NO_DATA }
        };
        let values: Vec<f32> = read.iter().map(as_stored).collect();
        if variable.y < variable.x {
            return Ok(values);
        }
        Ok((0..rows.len())
            .flat_map(|row| values.iter().skip(row).step_by(rows.len()).copied())
            .collect())
    }

    fn for_each_level_of_columns(
        &self,
        rows: Range<usize>,
        mut visit: impl FnMut(usize, &[Option<HeightBounds>]) -> Result<(), String>,
    ) -> Result<(), String> {
        let cell_count = rows.len() * self.source_axes().0.cell_count();
        let Vertical::Geopotential {
            variable,
            metres_per_unit,
            raised_by_metres,
        } = &self.vertical
        else {
            let Vertical::Heights(bounds) = &self.vertical else {
                unreachable!("the other kind of vertical axis is matched above")
            };
            return bounds
                .iter()
                .enumerate()
                .try_for_each(|(level, bounds)| visit(level, &vec![Some(*bounds); cell_count]));
        };
        let heights = |level: usize| -> Result<Vec<Option<f64>>, String> {
            let block = self.read_block(variable, level, rows.clone())?;
            Ok(block
                .iter()
                .map(|&value| {
                    (value != NO_DATA).then(|| {
                        geometric_height(f64::from(value) * metres_per_unit) + raised_by_metres
                    })
                })
                .collect())
        };
        let mut below = vec![None; cell_count];
        let mut at_level = heights(0)?;
        for level in 0..self.levels.len() {
            let above = if level + 1 < self.levels.len() {
                heights(level + 1)?
            } else {
                vec![None; cell_count]
            };
            let bounds: Vec<Option<HeightBounds>> = at_level
                .iter()
                .enumerate()
                .map(|(cell, height)| level_bounds(below[cell], (*height)?, above[cell]))
                .collect();
            visit(level, &bounds)?;
            below = std::mem::replace(&mut at_level, above);
        }
        Ok(())
    }

    pub fn fill(
        &self,
        layout: &VoxelLayout,
        shape: &VoxelShape,
        finest: &mut [&mut [f32]],
    ) -> Result<(), String> {
        let [columns, rows, slices] = layout.finest_voxel_counts();
        let (minimum_height, slice_metres) = match shape {
            VoxelShape::Region {
                minimum_height,
                maximum_height,
                ..
            } => (
                *minimum_height,
                (maximum_height - minimum_height) / slices as f64,
            ),
            VoxelShape::Box {
                half_sizes,
                center_height,
                ..
            } => (
                center_height - half_sizes[2],
                2.0 * half_sizes[2] / slices as f64,
            ),
        };
        let first_slice_above = |height: f64| {
            let slice = ((height - minimum_height) / slice_metres - 0.5).ceil();
            slice.clamp(0.0, slices as f64) as usize
        };
        let source_cells = self.source_cells(shape, columns, rows)?;

        for values in finest.iter_mut() {
            values.fill(NO_DATA);
        }
        for block_rows in self.row_blocks() {
            let first_cell = block_rows.start * self.source_axes().0.cell_count();
            self.for_each_level_of_columns(block_rows.clone(), |level, bounds| {
                let slices_of_cell: Vec<Range<usize>> = bounds
                    .iter()
                    .map(|bounds| match bounds {
                        Some(HeightBounds { low, high }) => {
                            first_slice_above(*low)..first_slice_above(*high)
                        }
                        None => 0..0,
                    })
                    .collect();
                let filled = slices_of_cell.iter().filter(|slices| !slices.is_empty());
                let Some(lowest) = filled.clone().map(|slices| slices.start).min() else {
                    return Ok(());
                };
                let highest = filled.map(|slices| slices.end).max().unwrap_or(lowest);
                for (variable, values) in self.variables.iter().zip(finest.iter_mut()) {
                    let block = self.read_block(variable, level, block_rows.clone())?;
                    values
                        .par_chunks_mut(columns * rows)
                        .enumerate()
                        .take(highest)
                        .skip(lowest)
                        .for_each(|(slice, slice_values)| {
                            for (value, &cell) in slice_values.iter_mut().zip(&source_cells) {
                                let Some(cell) = (cell as usize).checked_sub(first_cell) else {
                                    continue;
                                };
                                // the index of OFF_GRID is past the end of every block
                                if slices_of_cell
                                    .get(cell)
                                    .is_some_and(|slices| slices.contains(&slice))
                                {
                                    *value = block[cell];
                                }
                            }
                        });
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn source_cells(
        &self,
        shape: &VoxelShape,
        columns: usize,
        rows: usize,
    ) -> Result<Vec<u32>, String> {
        let (x_axis, y_axis) = self.source_axes();
        let width = x_axis.cell_count();
        if width as u64 * y_axis.cell_count() as u64 >= u64::from(OFF_GRID) {
            return Err(format!(
                "{width} cells along x are over what one upload may tile"
            ));
        }
        let cell = |column: usize, row: usize| (row * width + column) as u32;
        if let (
            Horizontal::Projected { crs, .. },
            VoxelShape::Region {
                west,
                south,
                east,
                north,
                ..
            },
        ) = (&self.horizontal, shape)
        {
            let to_grid = ToGrid::new(crs)?;
            let longitude_step = longitude_width(*west, *east).to_degrees() / columns as f64;
            let latitude_step = (north - south).to_degrees() / rows as f64;
            let (west, south) = (west.to_degrees(), south.to_degrees());
            return Ok((0..columns * rows)
                .into_par_iter()
                .map(|voxel| {
                    let longitude = west + ((voxel % columns) as f64 + 0.5) * longitude_step;
                    let latitude = south + ((voxel / columns) as f64 + 0.5) * latitude_step;
                    to_grid
                        .at(wrapped_longitude(longitude), latitude)
                        .filter(|&(x, y)| x_axis.contains(x) && y_axis.contains(y))
                        .map_or(OFF_GRID, |(x, y)| {
                            cell(x_axis.source_index_at(x), y_axis.source_index_at(y))
                        })
                })
                .collect());
        }

        let source_rows =
            y_axis.source_indices_between(y_axis.first_edge(), y_axis.last_edge(), rows);
        let is_whole_turn =
            matches!(self.horizontal, Horizontal::Geographic { .. }) && x_axis.is_whole_turn();
        let source_columns: Vec<usize> = if is_whole_turn {
            let first_edge = x_axis.first_edge();
            (0..columns)
                .map(|column| {
                    let longitude =
                        -180.0 + (column as f64 + 0.5) * DEGREES_IN_TURN / columns as f64;
                    let turned = (longitude - first_edge).rem_euclid(DEGREES_IN_TURN);
                    x_axis.source_index_at(first_edge + turned)
                })
                .collect()
        } else {
            x_axis.source_indices_between(x_axis.first_edge(), x_axis.last_edge(), columns)
        };
        Ok(source_rows
            .iter()
            .flat_map(|&row| source_columns.iter().map(move |&column| cell(column, row)))
            .collect())
    }
}

fn horizontal_axes(
    file: &NcFile,
    root: &NcGroup,
    variable: &GridVariable,
    placement: &ModelPlacement,
) -> Result<(Horizontal, f64), String> {
    let x_coordinate = coordinate(root, variable, variable.x);
    let y_coordinate = coordinate(root, variable, variable.y);
    let x_values = read_coordinate(file, x_coordinate)?;
    let y_values = read_coordinate(file, y_coordinate)?;
    let (x_metres, y_metres) = match (coordinate_role(x_coordinate), coordinate_role(y_coordinate))
    {
        (Role::Longitude, Role::Latitude) => {
            if placement.crs.is_some() || placement.longitude.is_some() {
                return Err(
                    "the file has longitudes and latitudes, so crs, longitude and latitude do not \
                     apply"
                        .to_string(),
                );
            }
            let mut latitude = Axis::new(y_coordinate.name(), y_values)?;
            if latitude.edges[1] < -90.0 || latitude.edges[latitude.edges.len() - 2] > 90.0 {
                return Err(format!(
                    "coordinate {} runs past the poles",
                    y_coordinate.name()
                ));
            }
            // cells centered on a pole reach past it
            for edge in &mut latitude.edges {
                *edge = edge.clamp(-90.0, 90.0);
            }
            let longitude = Axis::new(x_coordinate.name(), unwrapped_longitudes(x_values))?;
            return Ok((
                Horizontal::Geographic {
                    longitude,
                    latitude,
                },
                0.0,
            ));
        }
        (
            Role::ProjectedX {
                metres_per_unit: x_metres,
            },
            Role::ProjectedY {
                metres_per_unit: y_metres,
            },
        ) => (x_metres, y_metres),
        _ => {
            return Err(format!(
                "{} and {} are not longitude and latitude, or x and y",
                x_coordinate.name(),
                y_coordinate.name()
            ));
        }
    };

    let in_metres =
        |values: Vec<f64>, metres: f64| values.iter().map(|value| value * metres).collect();
    let x = Axis::new(x_coordinate.name(), in_metres(x_values, x_metres))?;
    let y = Axis::new(y_coordinate.name(), in_metres(y_values, y_metres))?;
    let overriding = placement
        .source_options
        .crs_overrides_the_files
        .then_some(placement.crs.as_ref())
        .flatten();
    let crs_in_file = match overriding {
        Some(_) => None,
        None => file_crs(root, variable)?,
    };
    let crs = match crs_in_file {
        Some(crs) => Some(crs),
        None => placement
            .crs
            .as_deref()
            .map(|crs| parse_crs_definition(crs).map_err(|reason| format!("crs {reason}")))
            .transpose()?,
    };
    let (crs, raised_by_metres) = match (crs, placement.position()) {
        (Some(crs), _) => (crs, 0.0),
        (None, Some(position)) => (
            azimuthal_crs_around(
                position.longitude_degrees,
                position.latitude_degrees,
                x.center(),
                y.center(),
            ),
            position.ellipsoid_height,
        ),
        _ => {
            return Err(format!(
                "{} and {} are metres on a grid the file gives no grid_mapping for: send crs, or \
                 the longitude and latitude of the grid's center",
                x_coordinate.name(),
                y_coordinate.name()
            ));
        }
    };
    metres_per_unit_of(&crs)?;
    Ok((Horizontal::Projected { x, y, crs }, raised_by_metres))
}

#[cfg(test)]
mod tests {
    use super::*;
    use netcdf_writer::{NcFileBuilder, NcWriteOptions};

    const LONGITUDES: &[f64] = &[0.0, 90.0, 180.0, 270.0];
    // north to south, as most weather models write them
    const LATITUDES: &[f64] = &[60.0, 0.0, -60.0];

    struct Coordinate {
        name: &'static str,
        units: &'static str,
        values: Vec<f64>,
    }

    struct Variable {
        name: &'static str,
        attributes: Vec<(&'static str, NcAttrValue)>,
        dimensions: Vec<&'static str>,
        values: Vec<f32>,
    }

    fn text(value: &str) -> NcAttrValue {
        NcAttrValue::Chars(value.to_string())
    }

    fn coordinate(name: &'static str, units: &'static str, values: &[f64]) -> Coordinate {
        Coordinate {
            name,
            units,
            values: values.to_vec(),
        }
    }

    fn open(
        coordinates: &[Coordinate],
        variables: &[Variable],
        options: &VoxelOptions,
        placement: &ModelPlacement,
    ) -> Result<NetcdfGrid, String> {
        let mut builder = NcFileBuilder::new();
        let mut dimensions = BTreeMap::new();
        for coordinate in coordinates {
            let dimension = builder
                .add_dimension(coordinate.name, coordinate.values.len() as u64)
                .unwrap();
            dimensions.insert(coordinate.name, dimension);
            let variable = builder
                .add_variable::<f64>(coordinate.name, &[dimension])
                .unwrap();
            builder
                .add_variable_attribute(variable, "units", text(coordinate.units))
                .unwrap();
            builder
                .write_variable(variable, &coordinate.values)
                .unwrap();
        }
        for variable in variables {
            let shape: Vec<_> = variable
                .dimensions
                .iter()
                .map(|name| dimensions[name])
                .collect();
            let written = builder.add_variable::<f32>(variable.name, &shape).unwrap();
            for (name, value) in &variable.attributes {
                builder
                    .add_variable_attribute(written, *name, value.clone())
                    .unwrap();
            }
            builder.write_variable(written, &variable.values).unwrap();
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grid.nc");
        let file = std::fs::File::create(&path).unwrap();
        builder.write(file, NcWriteOptions::default()).unwrap();
        NetcdfGrid::open(&path, options, placement)
    }

    struct Voxels {
        counts: [usize; 3],
        shape: VoxelShape,
        properties: Vec<Vec<f32>>,
    }

    impl Voxels {
        fn of(grid: &NetcdfGrid) -> Self {
            let (layout, shape) = grid.layout(1 << 20).unwrap();
            let counts = layout.finest_voxel_counts();
            let mut properties = vec![vec![0.0; counts.iter().product()]; grid.properties.len()];
            let mut finest: Vec<&mut [f32]> =
                properties.iter_mut().map(Vec::as_mut_slice).collect();
            grid.fill(&layout, &shape, &mut finest).unwrap();
            Self {
                counts,
                shape,
                properties,
            }
        }

        fn at(&self, property: usize, [x, y, z]: [usize; 3]) -> f32 {
            self.properties[property][(z * self.counts[1] + y) * self.counts[0] + x]
        }
    }

    fn numbered(count: usize) -> Vec<f32> {
        (0..count).map(|index| index as f32).collect()
    }

    fn ocean(name: &'static str, values: Vec<f32>) -> Variable {
        Variable {
            name,
            attributes: vec![("_FillValue", NcAttrValue::Floats(vec![-1.0]))],
            dimensions: vec!["time", "depth", "lat", "lon"],
            values,
        }
    }

    fn ocean_coordinates() -> Vec<Coordinate> {
        vec![
            coordinate("time", "days since 2000-01-01", &[10.0, 20.0]),
            coordinate("depth", "m", &[5.0, 15.0]),
            coordinate("lat", "degrees_north", LATITUDES),
            coordinate("lon", "degrees_east", LONGITUDES),
        ]
    }

    #[test]
    fn depths_and_eastern_longitudes_land_at_their_place_at_the_chosen_time() {
        let mut salinity = numbered(48);
        // step 1, depth 5 m, 60 north, 0 east
        salinity[24] = -1.0;
        let grid = open(
            &ocean_coordinates(),
            &[ocean("water temp", numbered(48)), ocean("sample", salinity)],
            &VoxelOptions {
                variables: None,
                time_step: 1,
            },
            &ModelPlacement::default(),
        )
        .unwrap();
        assert_eq!(grid.time.as_deref(), Some("20 days since 2000-01-01"));
        let ids: Vec<&str> = grid.properties.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["water_temp", "variable_sample"]);

        let voxels = Voxels::of(&grid);
        assert_eq!(voxels.counts, [4, 3, 2]);
        let VoxelShape::Region {
            west,
            east,
            north,
            minimum_height,
            maximum_height,
            ..
        } = voxels.shape
        else {
            panic!("longitudes and latitudes make a region");
        };
        assert_eq!((west, east), (-std::f64::consts::PI, std::f64::consts::PI));
        assert_eq!(north, std::f64::consts::FRAC_PI_2);
        assert_eq!((minimum_height, maximum_height), (-20.0, 0.0));

        // the voxel from 0 to 90 east has its center on the edge of the cells of 0 and 90 east
        let top_north = [2, 2, 1];
        assert_eq!(voxels.at(0, top_north), 25.0);
        assert_eq!(voxels.at(1, [1, 2, 1]), NO_DATA);
        // step 1, depth 15 m, 60 south, 0 east
        assert_eq!(voxels.at(0, [1, 0, 0]), 44.0);
    }

    #[test]
    fn pressure_levels_take_the_height_of_the_geopotential_in_their_column() {
        let gravity = STANDARD_GRAVITY as f32;
        // 1000 hPa is written first, and the second column is 1000 m higher
        let mut geopotential = vec![0.0; 8];
        for (index, metres) in [0.0, 1000.0, 0.0, 1000.0, 2000.0, 3000.0, 2000.0, 3000.0]
            .into_iter()
            .enumerate()
        {
            geopotential[index] = metres * gravity;
        }
        let coordinates = [
            coordinate("level", "hPa", &[1000.0, 800.0]),
            coordinate("latitude", "degrees_north", &[1.0, 2.0]),
            coordinate("longitude", "degrees_east", &[179.0, 181.0]),
        ];
        let dimensions = vec!["level", "latitude", "longitude"];
        let temperature = Variable {
            name: "t",
            attributes: Vec::new(),
            dimensions: dimensions.clone(),
            values: numbered(8),
        };
        let heights = Variable {
            name: "z",
            attributes: vec![
                ("standard_name", text("geopotential")),
                ("units", text("m**2 s**-2")),
            ],
            dimensions,
            values: geopotential,
        };
        let grid = open(
            &coordinates,
            &[heights, temperature],
            &VoxelOptions::default(),
            &ModelPlacement::default(),
        )
        .unwrap();
        assert_eq!(grid.properties.len(), 1);

        let voxels = Voxels::of(&grid);
        let VoxelShape::Region {
            west,
            east,
            minimum_height,
            maximum_height,
            ..
        } = voxels.shape
        else {
            panic!("longitudes and latitudes make a region");
        };
        assert!(
            west > 0.0 && east < 0.0,
            "the grid crosses the antimeridian"
        );
        // -1000 to 1000 m, 1000 to 3000 m, and 1000 m more in the second column
        assert!((minimum_height + 1000.0).abs() < 2.0);
        assert!((maximum_height - 4000.0).abs() < 4.0);
        let slice_metres = (maximum_height - minimum_height) / voxels.counts[2] as f64;
        let slice_at = |height: f64| ((height - minimum_height) / slice_metres) as usize;
        assert_eq!(voxels.at(0, [0, 0, slice_at(500.0)]), 0.0);
        assert_eq!(voxels.at(0, [0, 0, slice_at(2900.0)]), 4.0);
        assert_eq!(voxels.at(0, [1, 0, slice_at(2900.0)]), 5.0);
        assert_eq!(voxels.at(0, [1, 1, slice_at(1500.0)]), 3.0);
        assert_eq!(voxels.at(0, [0, 0, slice_at(3900.0)]), NO_DATA);
        assert_eq!(voxels.at(0, [1, 0, slice_at(-900.0)]), NO_DATA);
    }

    fn refusal(coordinates: &[Coordinate], dimensions: &[&'static str]) -> String {
        let count = dimensions
            .iter()
            .map(|name| {
                let found = coordinates.iter().find(|other| other.name == *name);
                found.unwrap().values.len()
            })
            .product();
        let variable = Variable {
            name: "t2m",
            attributes: Vec::new(),
            dimensions: dimensions.to_vec(),
            values: numbered(count),
        };
        open(
            coordinates,
            &[variable],
            &VoxelOptions::default(),
            &ModelPlacement::default(),
        )
        .err()
        .unwrap()
    }

    #[test]
    fn a_file_without_heights_is_refused_with_the_reason() {
        let flat = refusal(&ocean_coordinates(), &["time", "lat", "lon"]);
        assert!(
            flat.starts_with("t2m (time, lat, lon) has no vertical axis"),
            "{flat}"
        );

        let mut coordinates = ocean_coordinates();
        coordinates[1] = coordinate("level", "hPa", &[1000.0, 500.0]);
        let pressure = refusal(&coordinates, &["level", "lat", "lon"]);
        assert!(pressure.contains("no geopotential"), "{pressure}");

        coordinates[1] = coordinate("lev", "sigma_level", &[1.0, 0.5]);
        let sigma = refusal(&coordinates, &["lev", "lat", "lon"]);
        assert!(sigma.contains("lev in \"sigma_level\""), "{sigma}");
    }

    fn projected(half_width_metres: f64, placement: &ModelPlacement) -> Result<NetcdfGrid, String> {
        let center_x = 500_000.0;
        let center_y = 5_000_000.0;
        let offsets = [-0.5, 0.5].map(|half| half * half_width_metres);
        open(
            &[
                coordinate("z", "km", &[0.5, 1.5]),
                coordinate("y", "m", &offsets.map(|offset| center_y + offset)),
                coordinate("x", "m", &offsets.map(|offset| center_x + offset)),
            ],
            &[Variable {
                name: "reflectivity",
                attributes: Vec::new(),
                dimensions: vec!["z", "y", "x"],
                values: numbered(8),
            }],
            &VoxelOptions::default(),
            placement,
        )
    }

    #[test]
    fn projected_metres_make_a_box_in_the_upload_crs() {
        let utm = ModelPlacement {
            crs: Some("EPSG:32631".to_string()),
            ..ModelPlacement::default()
        };
        let voxels = Voxels::of(&projected(10_000.0, &utm).unwrap());
        let VoxelShape::Box {
            to_earth,
            half_sizes,
            center_height,
        } = voxels.shape
        else {
            panic!("projected metres make a box");
        };
        // UTM's central meridian has a scale of 0.9996
        assert!(
            (half_sizes[0] - 10_000.0 / 0.9996).abs() < 0.1,
            "{half_sizes:?}"
        );
        assert_eq!((half_sizes[2], center_height), (1000.0, 1000.0));
        // zone 31's central meridian is 3 east
        let longitude = to_earth[13].atan2(to_earth[12]).to_degrees();
        assert!((longitude - 3.0).abs() < 1e-6, "{longitude}");
        let grid_north_eastward =
            to_earth[5] * 3f64.to_radians().cos() - to_earth[4] * 3f64.to_radians().sin();
        assert!(grid_north_eastward.abs() < 1e-6, "{grid_north_eastward}");
        assert_eq!(voxels.at(0, [1, 0, 1]), 5.0);

        let unplaced = projected(10_000.0, &ModelPlacement::default())
            .err()
            .unwrap();
        assert!(unplaced.contains("send crs"), "{unplaced}");
    }

    #[test]
    fn a_projected_grid_too_wide_for_a_flat_box_is_put_on_longitudes_and_latitudes() {
        let radar_site = ModelPlacement {
            longitude: Some(-86.0),
            latitude: Some(34.0),
            ..ModelPlacement::default()
        };
        let voxels = Voxels::of(&projected(300_000.0, &radar_site).unwrap());
        let VoxelShape::Region {
            west,
            south,
            east,
            north,
            ..
        } = voxels.shape
        else {
            panic!("600 km across is too wide for a box");
        };
        assert!(((west + east) / 2.0).to_degrees() + 86.0 < 1e-6);
        // 300 km along the meridian is 2.70 degrees
        assert!(
            (north.to_degrees() - 36.70).abs() < 0.03,
            "{}",
            north.to_degrees()
        );
        assert!(south.to_degrees() < 31.31 && south.to_degrees() > 31.2);
        let [columns, rows, slices] = voxels.counts;
        assert_eq!(voxels.at(0, [columns - 1, rows - 1, slices - 1]), 7.0);
        assert_eq!(voxels.at(0, [0, 0, 0]), 0.0);
    }

    #[test]
    fn a_grid_placed_by_a_position_starts_at_its_height() {
        let heights_at = |ellipsoid_height: Option<f64>| {
            let placement = ModelPlacement {
                longitude: Some(-86.0),
                latitude: Some(34.0),
                ellipsoid_height,
                ..ModelPlacement::default()
            };
            let voxels = Voxels::of(&projected(300_000.0, &placement).unwrap());
            assert_eq!(voxels.at(0, [0, 0, 0]), 0.0);
            let VoxelShape::Region {
                minimum_height,
                maximum_height,
                ..
            } = voxels.shape
            else {
                panic!("600 km across is too wide for a box");
            };
            [minimum_height, maximum_height]
        };
        assert_eq!(
            heights_at(Some(512.5)),
            heights_at(None).map(|height| height + 512.5)
        );
    }
}
