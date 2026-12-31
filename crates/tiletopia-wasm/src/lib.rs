mod shape;
mod solids;

use serde::Serialize;
use serde_json::Value;
use shape::{Shape, shape_by_element_id};
use solids::PackedSolids;
use std::collections::{BTreeMap, HashMap};
use tiletopia_core::bounding_volume::Aabb;
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::{self, MeshTilingConfig, tile_meshes_in_memory};
use tiletopia_core::spatial::enu_to_ecef_matrix;
use tiletopia_ingest::IngestError;
use tiletopia_ingest::ifc_edit::{delete_product, translate_placement};
use tiletopia_ingest::ifc_elements::{
    ExtractedElement, ModelOrigin, PropertyValue, element_locations, extract_elements_from_scan,
};
use tiletopia_ingest::ifc_property_write::{
    PropertyLiteral, SetProperty, rewrite_property, set_property_of_elements,
};
use tiletopia_ingest::ifc_reader::{
    DeclaredPlace, IfcElements, MapUnit, Rooms, declared_place, read_elements_with_progress,
};
use wasm_bindgen::prelude::*;

#[cfg(target_family = "wasm")]
mod cpp_allocator;

const MOST_MESH_BYTES: u64 = 2_500_000_000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Element {
    id: String,
    express_id: u32,
    parent_express_id: Option<u32>,
    tree_kind: &'static str,
    class: String,
    name: Option<String>,
    storey: Option<String>,
    base_height: Option<f64>,
    location: Option<Location>,
    shape: Option<Shape>,
    properties: Vec<Property>,
}

#[derive(Serialize)]
struct Location {
    longitude: f64,
    latitude: f64,
    height: f64,
    radius: f64,
}

#[derive(Serialize)]
struct Property {
    key: String,
    value: Value,
    units: Option<String>,
}

impl Element {
    fn new(element: ExtractedElement, shape: Option<Shape>) -> Self {
        let properties = element
            .properties
            .into_iter()
            .map(|property| Property {
                key: property.key,
                value: match property.value {
                    PropertyValue::Text(text) => text.into(),
                    PropertyValue::Number(number) => number.into(),
                    PropertyValue::Boolean(boolean) => boolean.into(),
                },
                units: property.units,
            })
            .collect();
        Self {
            id: element.global_id,
            express_id: element.express_id,
            parent_express_id: element.parent_express_id,
            tree_kind: element.tree_kind.as_str(),
            class: element.class,
            name: element.name,
            storey: element.storey,
            base_height: element.base_height,
            location: element.location.map(|location| Location {
                longitude: location.longitude,
                latitude: location.latitude,
                height: location.height,
                radius: location.radius,
            }),
            shape,
            properties,
        }
    }
}

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum FilePlace {
    Site {
        longitude_degrees: f64,
        latitude_degrees: f64,
        height_metres: f64,
        x_axis_from_east_radians: f64,
    },
    MapConversion {
        crs: String,
        eastings: f64,
        northings: f64,
        map_unit: FileMapUnit,
        orthogonal_height_metres: f64,
        x_axis_from_grid_east_radians: f64,
    },
    Unusable {
        reason: String,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum FileMapUnit {
    Degree,
    Metres(f64),
}

#[wasm_bindgen(typescript_custom_section)]
const FILE_PLACE_TYPES: &str = "\
export type FilePlace =
  | {
      kind: 'site';
      longitudeDegrees: number;
      latitudeDegrees: number;
      heightMetres: number;
      xAxisFromEastRadians: number;
    }
  | {
      kind: 'mapConversion';
      crs: string;
      eastings: number;
      northings: number;
      mapUnit: 'degree' | { metres: number };
      orthogonalHeightMetres: number;
      xAxisFromGridEastRadians: number;
    }
  | { kind: 'unusable'; reason: string };
";

fn file_place_of(
    declared: Result<Option<DeclaredPlace>, IngestError>,
) -> Result<Option<FilePlace>, IngestError> {
    match declared {
        Ok(None) => Ok(None),
        Ok(Some(DeclaredPlace::Site(site))) => Ok(Some(FilePlace::Site {
            longitude_degrees: site.longitude,
            latitude_degrees: site.latitude,
            height_metres: site.elevation,
            x_axis_from_east_radians: site.x_axis_from_east_radians,
        })),
        Ok(Some(DeclaredPlace::Map(map))) => Ok(Some(FilePlace::MapConversion {
            crs: map.crs.definition(),
            eastings: map.eastings,
            northings: map.northings,
            map_unit: match map.map_unit {
                MapUnit::Degree => FileMapUnit::Degree,
                MapUnit::Metres(metres) => FileMapUnit::Metres(metres),
            },
            orthogonal_height_metres: map.orthogonal_height_metres,
            x_axis_from_grid_east_radians: map.x_axis_from_grid_east_radians,
        })),
        Err(IngestError::ParseError(reason)) => Ok(Some(FilePlace::Unusable { reason })),
        Err(error) => Err(error),
    }
}

#[wasm_bindgen]
pub struct IfcModel {
    tileset: String,
    elements: String,
    glb_by_uri: BTreeMap<String, Vec<u8>>,
    missing_geometry: Option<String>,
    center: [f64; 2],
    place: Option<FilePlace>,
    solids: PackedSolids,
}

#[wasm_bindgen]
impl IfcModel {
    #[wasm_bindgen(getter)]
    pub fn tileset(&self) -> String {
        self.tileset.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn elements(&self) -> String {
        self.elements.clone()
    }

    #[wasm_bindgen(getter, js_name = missingGeometry)]
    pub fn missing_geometry(&self) -> Option<String> {
        self.missing_geometry.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn center(&self) -> Vec<f64> {
        self.center.to_vec()
    }

    #[wasm_bindgen(getter, unchecked_return_type = "FilePlace | undefined")]
    pub fn place(&self) -> Result<JsValue, JsError> {
        let Some(place) = &self.place else {
            return Ok(JsValue::UNDEFINED);
        };
        Ok(js_sys::JSON::parse(&serde_json::to_string(place)?)
            .expect("serde_json writes valid JSON"))
    }

    #[wasm_bindgen(getter, js_name = solidSizes)]
    pub fn solid_sizes(&self) -> Result<String, JsError> {
        Ok(self.solids.sizes_json()?)
    }

    #[wasm_bindgen(js_name = takeSolidPositions)]
    pub fn take_solid_positions(&mut self) -> Vec<f32> {
        self.solids.take_positions()
    }

    #[wasm_bindgen(js_name = takeSolidIndices)]
    pub fn take_solid_indices(&mut self) -> Vec<u32> {
        self.solids.take_indices()
    }

    #[wasm_bindgen(js_name = tileUris)]
    pub fn tile_uris(&self) -> Vec<String> {
        self.glb_by_uri.keys().cloned().collect()
    }

    #[wasm_bindgen(js_name = takeGlb)]
    pub fn take_glb(&mut self, uri: &str) -> Option<Vec<u8>> {
        self.glb_by_uri.remove(uri)
    }
}

#[wasm_bindgen(js_name = openIfc)]
pub fn open_ifc(
    source: Vec<u8>,
    on_progress: &js_sys::Function,
    center_of_other_model: Option<Vec<f64>>,
) -> Result<IfcModel, JsError> {
    let center = center_of_other_model
        .map(|center| {
            <[f64; 2]>::try_from(center).map_err(|_| JsError::new("a center is an x and a y"))
        })
        .transpose()?;
    model_of(source, center, |step, fraction_done| {
        on_progress
            .call2(&JsValue::NULL, &step.name().into(), &fraction_done.into())
            .expect("the progress callback does not throw");
    })
    .map_err(|reason| JsError::new(&reason))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    Shapes,
    Properties,
    Tiles,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::Shapes => "shapes",
            Self::Properties => "properties",
            Self::Tiles => "tiles",
        }
    }
}

fn literal_of(value: &JsValue) -> Result<PropertyLiteral, JsError> {
    if let Some(text) = value.as_string() {
        return Ok(PropertyLiteral::Text(text));
    }
    if let Some(number) = value.as_f64() {
        return Ok(PropertyLiteral::Number(number));
    }
    if let Some(boolean) = value.as_bool() {
        return Ok(PropertyLiteral::Boolean(boolean));
    }
    Err(JsError::new(
        "a property value is a text, a number or a boolean",
    ))
}

#[wasm_bindgen(js_name = changeProperty)]
pub fn change_property(
    source: &[u8],
    express_id: u32,
    key: &str,
    value: &JsValue,
) -> Result<Vec<u8>, JsError> {
    rewrite_property(source, express_id, key, &literal_of(value)?)
        .map_err(|error| JsError::new(&error.reason(key)))
}

#[wasm_bindgen(js_name = addProperty)]
pub fn add_property(
    source: &[u8],
    express_ids: &[u32],
    set_name: &str,
    name: &str,
    value: &JsValue,
) -> Result<Vec<u8>, JsError> {
    let property = SetProperty {
        set_name,
        name,
        value: &literal_of(value)?,
    };
    set_property_of_elements(source, express_ids, &property)
        .map_err(|error| JsError::new(&error.reason(&format!("{set_name}.{name}"))))
}

#[wasm_bindgen(js_name = moveElement)]
pub fn move_element(
    source: &[u8],
    express_id: u32,
    x_metres: f64,
    y_metres: f64,
    z_metres: f64,
) -> Result<Vec<u8>, JsError> {
    Ok(translate_placement(
        source,
        express_id,
        [x_metres, y_metres, z_metres],
    )?)
}

#[wasm_bindgen(js_name = deleteElement)]
pub fn delete_element(source: &[u8], express_id: u32) -> Result<Vec<u8>, JsError> {
    Ok(delete_product(source, express_id)?)
}

fn model_of(
    source: Vec<u8>,
    center_of_other_model: Option<[f64; 2]>,
    mut on_progress: impl FnMut(Step, Option<f64>),
) -> Result<IfcModel, String> {
    let IfcElements {
        mut meshes,
        dropped,
        scan,
    } = read_elements_with_progress(&source, MOST_MESH_BYTES, Rooms::Meshed, |fraction_meshed| {
        on_progress(Step::Shapes, Some(fraction_meshed));
    })
    .map_err(|error| error.to_string())?;
    if meshes.is_empty() {
        return Err(dropped
            .summary()
            .unwrap_or_else(|| "the IFC has no element with geometry".to_string()));
    }

    on_progress(Step::Properties, None);
    let mut bounds = Aabb::empty();
    for position in meshes.iter().flat_map(|mesh| &mesh.positions) {
        bounds.expand_point(*position);
    }
    let [bounds_x, bounds_y, _] = bounds.center();
    let [center_x, center_y] = center_of_other_model.unwrap_or([bounds_x, bounds_y]);
    let center_at_null_island = ModelOrigin {
        longitude: 0.0,
        latitude: 0.0,
        height: 0.0,
        x_axis_from_east_radians: 0.0,
        model_point: [center_x, center_y, 0.0],
    };
    let locations = element_locations(
        meshes
            .iter()
            .filter_map(|mesh| Some((mesh.asset_id.as_deref()?, mesh.positions.as_slice()))),
        center_at_null_island,
    );
    let mut shapes = shape_by_element_id(&meshes);
    let mut elements = Vec::new();
    extract_elements_from_scan(
        &source,
        &scan,
        &locations,
        center_at_null_island,
        None,
        |element| {
            let shape = shapes.remove(&element.global_id);
            elements.push(Element::new(element, shape));
            Ok(())
        },
    )
    .map_err(|error| error.to_string())?;
    let place = file_place_of(declared_place(&source, &scan)).map_err(|error| error.to_string())?;
    drop(scan);
    drop(source);

    on_progress(Step::Tiles, None);
    for position in meshes.iter_mut().flat_map(|mesh| &mut mesh.positions) {
        position[0] -= center_x;
        position[1] -= center_y;
    }
    let meshes: Vec<mesh_tiler::MeshData> = meshes.into_iter().map(Into::into).collect();
    let tiles = tile_meshes_in_memory(
        &meshes,
        &MeshTilingConfig {
            root_transform: Some(enu_to_ecef_matrix(0.0, 0.0, 0.0)),
            cad_edges: true,
            content_y_up: true,
            mesh_compression: MeshCompression::Meshopt,
            ..Default::default()
        },
    )
    .map_err(|error| error.to_string())?;
    let class_by_element_id: HashMap<&str, &str> = elements
        .iter()
        .map(|element| (element.id.as_str(), element.class.as_str()))
        .collect();
    Ok(IfcModel {
        center: [center_x, center_y],
        place,
        solids: PackedSolids::pack(&meshes, &class_by_element_id),
        tileset: serde_json::to_string(&tiles.tileset).map_err(|error| error.to_string())?,
        elements: serde_json::to_string(&elements).map_err(|error| error.to_string())?,
        glb_by_uri: tiles.glb_by_uri,
        missing_geometry: dropped.summary(),
    })
}

#[cfg(test)]
mod tests {
    use super::{IfcModel, Step, model_of};
    use serde_json::{Value, json};

    const WALL_FAR_FROM_ZERO_IFC: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('wall.ifc','2026-12-15',(''),(''),'','','');
FILE_SCHEMA(('IFC4'));
ENDSEC;
DATA;
#1=IFCPROJECT('0Project00000000000000',$,'Test',$,$,$,$,(#10),#7);
#2=IFCSITE('0Site00000000000000000',$,'Plot',$,$,$,$,$,.ELEMENT.,$,$,$,$,$);
#3=IFCBUILDING('0Building0000000000000',$,'House',$,$,$,$,$,.ELEMENT.,$,$,$);
#4=IFCBUILDINGSTOREY('0Storey000000000000000',$,'Ground floor',$,$,#23,$,$,.ELEMENT.,0.);
#5=IFCRELAGGREGATES('0Rel1',$,$,$,#1,(#2));
#6=IFCRELAGGREGATES('0Rel2',$,$,$,#2,(#3));
#7=IFCUNITASSIGNMENT((#8));
#8=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);
#9=IFCRELAGGREGATES('0Rel3',$,$,$,#3,(#4));
#10=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-5,#11,$);
#11=IFCAXIS2PLACEMENT3D(#12,$,$);
#12=IFCCARTESIANPOINT((0.,0.,0.));
#13=IFCGEOMETRICREPRESENTATIONSUBCONTEXT('Body','Model',*,*,*,*,#10,$,.MODEL_VIEW.,$);
#20=IFCLOCALPLACEMENT($,#21);
#21=IFCAXIS2PLACEMENT3D(#22,$,$);
#22=IFCCARTESIANPOINT((155000.,463000.,10.));
#23=IFCLOCALPLACEMENT($,#24);
#24=IFCAXIS2PLACEMENT3D(#25,$,$);
#25=IFCCARTESIANPOINT((155000.,463000.,9.));
#30=IFCRECTANGLEPROFILEDEF(.AREA.,'WallProfile',#31,4.,0.3);
#31=IFCAXIS2PLACEMENT2D(#32,$);
#32=IFCCARTESIANPOINT((0.,0.));
#40=IFCEXTRUDEDAREASOLID(#30,#11,#42,2.5);
#42=IFCDIRECTION((0.,0.,1.));
#50=IFCSHAPEREPRESENTATION(#13,'Body','SweptSolid',(#40));
#51=IFCPRODUCTDEFINITIONSHAPE($,$,(#50));
#100=IFCWALL('0Wall00000000000000000',$,'Front wall',$,$,#20,#51,$,$);
#101=IFCRELCONTAINEDINSPATIALSTRUCTURE('0Rel4',$,$,$,(#100),#4);
#110=IFCPROPERTYSINGLEVALUE('FireRating',$,IFCLABEL('REI60'),$);
#111=IFCPROPERTYSET('0Pset00000000000000000',$,'Pset_WallCommon',$,(#110));
#112=IFCRELDEFINESBYPROPERTIES('0Rel5',$,$,$,(#100),#111);
ENDSEC;
END-ISO-10303-21;
";

    pub fn opened_wall() -> IfcModel {
        model_of(WALL_FAR_FROM_ZERO_IFC.as_bytes().to_vec(), None, |_, _| {}).unwrap()
    }

    #[test]
    fn a_wall_has_its_properties_and_a_tile_centred_on_the_placement() {
        let model = opened_wall();

        let elements: Vec<Value> = serde_json::from_str(&model.elements).unwrap();
        let wall = elements
            .iter()
            .find(|element| element["id"] == "0Wall00000000000000000")
            .expect("the wall is listed");
        assert_eq!(wall["class"], "IfcWall");
        assert_eq!(wall["name"], "Front wall");
        assert_eq!(wall["storey"], "Ground floor");
        assert_eq!(wall["treeKind"], "element");
        let volume = wall["shape"]["volume"].as_f64().unwrap();
        let area = wall["shape"]["area"].as_f64().unwrap();
        let least_x = wall["shape"]["minimum"][0].as_f64().unwrap();
        assert!((volume - 4.0 * 0.3 * 2.5).abs() < 1e-3, "{volume}");
        assert!(
            (area - 2.0 * (4.0 * 0.3 + 4.0 * 2.5 + 0.3 * 2.5)).abs() < 1e-3,
            "{area}"
        );
        assert!((least_x - 154_998.0).abs() < 0.01, "{least_x}");
        let wall_height = wall["location"]["height"].as_f64().unwrap();
        assert!((wall_height - 11.25).abs() < 0.01, "{wall:?}");
        let storey = elements
            .iter()
            .find(|element| element["expressId"] == wall["parentExpressId"])
            .expect("the storey is listed");
        assert_eq!(storey["treeKind"], "model");
        let base_height = storey["baseHeight"].as_f64().unwrap();
        assert!((base_height - 9.0).abs() < 0.01, "{storey:?}");
        let properties = wall["properties"].as_array().unwrap();
        assert!(
            properties.iter().any(|property| {
                property["key"] == "Pset_WallCommon.FireRating" && property["value"] == "REI60"
            }),
            "{properties:?}"
        );

        let tileset: Value = serde_json::from_str(&model.tileset).unwrap();
        let root = &tileset["root"];
        let uri = root["content"]["uri"].as_str().unwrap();
        assert!(model.glb_by_uri[uri].starts_with(b"glTF"));
        let number = |value: &Value| value.as_f64().unwrap();
        let center: [f64; 3] =
            std::array::from_fn(|axis| number(&root["boundingVolume"]["box"][axis]));
        assert!(center[0].abs() < 0.01, "{center:?}");
        let world: [f64; 3] = std::array::from_fn(|axis| {
            let rotated: f64 = (0..3)
                .map(|column| number(&root["transform"][4 * column + axis]) * center[column])
                .sum();
            rotated + number(&root["transform"][12 + axis])
        });
        assert!((world[0] - 6_378_148.25).abs() < 0.01, "{world:?}");
        assert!(world[1].abs() < 0.01 && world[2].abs() < 0.01, "{world:?}");
    }

    #[test]
    fn a_room_has_a_shape_and_a_location() {
        let room = "#120=IFCSPACE('0Space0000000000000000',$,'Kitchen',$,$,#20,#51,$,.ELEMENT.,.SPACE.,$);\n\
                    #121=IFCRELAGGREGATES('0Rel6',$,$,$,#4,(#120));\nENDSEC;\nEND-ISO";
        let source = WALL_FAR_FROM_ZERO_IFC.replace("ENDSEC;\nEND-ISO", room);

        let model = model_of(source.into_bytes(), None, |_, _| {}).unwrap();

        let elements: Vec<Value> = serde_json::from_str(&model.elements).unwrap();
        let kitchen = elements
            .iter()
            .find(|element| element["id"] == "0Space0000000000000000")
            .expect("the room is listed");
        let volume = kitchen["shape"]["volume"].as_f64().unwrap();
        assert!((volume - 4.0 * 0.3 * 2.5).abs() < 1e-3, "{volume}");
        assert!(kitchen["location"].is_object(), "{kitchen:?}");
    }

    #[test]
    fn a_model_is_placed_around_the_centre_of_another_model() {
        let center = Some([154_990.0, 463_000.0]);
        let model = model_of(
            WALL_FAR_FROM_ZERO_IFC.as_bytes().to_vec(),
            center,
            |_, _| {},
        )
        .unwrap();
        let tileset: Value = serde_json::from_str(&model.tileset).unwrap();
        let x = tileset["root"]["boundingVolume"]["box"][0]
            .as_f64()
            .unwrap();
        assert!((x - 10.0).abs() < 0.01, "{x}");
    }

    const SITE_WITHOUT_COORDINATES: &str = "'Plot',$,$,$,$,$,.ELEMENT.,$,$,$,$,$);";
    const SITE_WITH_COORDINATES: &str = "'Plot',$,$,$,$,$,.ELEMENT.,(51,30,0),(0,7,30),12.5,$,$);";

    fn place_of(source: String) -> Value {
        let model = model_of(source.into_bytes(), None, |_, _| {}).unwrap();
        assert!((model.center[0] - 155_000.0).abs() < 0.01);
        serde_json::to_value(model.place).unwrap()
    }

    fn wall_with(entities: &str) -> String {
        WALL_FAR_FROM_ZERO_IFC.replace("ENDSEC;\nEND-ISO", &format!("{entities}\nENDSEC;\nEND-ISO"))
    }

    #[test]
    fn a_model_without_coordinates_has_no_place() {
        assert_eq!(place_of(wall_with("")), Value::Null);
    }

    #[test]
    fn a_site_places_a_model_turned_by_true_north() {
        let source = wall_with("#14=IFCDIRECTION((1.,0.));")
            .replace("1.E-5,#11,$)", "1.E-5,#11,#14)")
            .replace(SITE_WITHOUT_COORDINATES, SITE_WITH_COORDINATES);

        assert_eq!(
            place_of(source),
            json!({
                "kind": "site",
                "longitudeDegrees": 0.125,
                "latitudeDegrees": 51.5,
                "heightMetres": 12.5,
                "xAxisFromEastRadians": std::f64::consts::FRAC_PI_2,
            })
        );
    }

    #[test]
    fn a_map_conversion_is_returned_as_declared_and_outranks_the_site() {
        let source = wall_with(
            "#60=IFCPROJECTEDCRS('epsg:32632',$,$,$,$,$,#62);\n\
             #61=IFCMAPCONVERSION(#10,#60,600000000.,5000000000.,7000.,0.,1.,1000.);\n\
             #62=IFCSIUNIT(*,.LENGTHUNIT.,.MILLI.,.METRE.);",
        )
        .replace(SITE_WITHOUT_COORDINATES, SITE_WITH_COORDINATES);

        assert_eq!(
            place_of(source),
            json!({
                "kind": "mapConversion",
                "crs": "EPSG:32632",
                "eastings": 600_000_000.0,
                "northings": 5_000_000_000.0,
                "mapUnit": { "metres": 0.001 },
                "orthogonalHeightMetres": 7.0,
                "xAxisFromGridEastRadians": std::f64::consts::FRAC_PI_2,
            })
        );
    }

    #[test]
    fn a_map_conversion_in_degrees_has_degrees_as_its_map_unit() {
        let place = place_of(wall_with(
            "#60=IFCGEOGRAPHICCRS('EPSG:4326',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,10.,20.,5.,1.,0.,1.);",
        ));

        assert_eq!(place["mapUnit"], "degree");
        assert_eq!(place["eastings"], 10.0);
        assert_eq!(place["orthogonalHeightMetres"], 5.0);
    }

    #[test]
    fn a_map_crs_given_only_as_well_known_text_is_returned_as_that_text() {
        let place = place_of(wall_with(
            "#60=IFCPROJECTEDCRS('LocalGrid',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,1000.,2000.,0.,1.,0.,1.);\n\
             #63=IFCWELLKNOWNTEXT('PROJCRS[\"LocalGrid\"]',#60);",
        ));

        assert_eq!(place["crs"], "PROJCRS[\"LocalGrid\"]");
    }

    #[test]
    fn unusable_map_coordinates_fall_back_to_the_site_or_have_a_reason() {
        for (crs, eastings, reason) in [
            ("EPSG:32632", "0.,0.", "zero"),
            ("LocalGrid", "1000.,2000.", "LocalGrid"),
        ] {
            let source = wall_with(&format!(
                "#60=IFCPROJECTEDCRS('{crs}',$,$,$,$,$,$);\n\
                 #61=IFCMAPCONVERSION(#10,#60,{eastings},0.,0.,1.,1.);"
            ));

            let place = place_of(source.clone());
            assert_eq!(place["kind"], "unusable");
            let text = place["reason"].as_str().unwrap();
            assert!(text.contains(reason), "{text}");
            assert!(!text.contains("upload"), "{text}");

            let place = place_of(source.replace(SITE_WITHOUT_COORDINATES, SITE_WITH_COORDINATES));
            assert_eq!(place["kind"], "site");
            assert_eq!(place["latitudeDegrees"], 51.5);
            assert_eq!(place["xAxisFromEastRadians"], std::f64::consts::FRAC_PI_2);
        }
    }

    #[test]
    fn a_file_that_is_not_an_ifc_is_refused() {
        let reason = model_of(b"%PDF-1.7".to_vec(), None, |_, _| {})
            .err()
            .unwrap();
        assert!(!reason.is_empty());
    }

    #[test]
    fn progress_rises_to_one_for_shapes_then_reaches_properties_and_tiles() {
        let mut fractions_meshed = Vec::new();
        let mut later_steps = Vec::new();
        model_of(
            WALL_FAR_FROM_ZERO_IFC.as_bytes().to_vec(),
            None,
            |step, fraction_done| match fraction_done {
                Some(fraction) => {
                    assert_eq!(step, Step::Shapes);
                    assert!(later_steps.is_empty(), "{later_steps:?}");
                    fractions_meshed.push(fraction);
                }
                None => later_steps.push(step),
            },
        )
        .unwrap();
        assert!(
            fractions_meshed.is_sorted_by(|earlier, later| earlier < later),
            "{fractions_meshed:?}"
        );
        assert_eq!(fractions_meshed.last(), Some(&1.0));
        assert_eq!(later_steps, [Step::Properties, Step::Tiles]);
    }
}
