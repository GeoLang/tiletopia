use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use tiletopia_core::bounding_volume::Aabb;
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::{self, MeshTilingConfig, tile_meshes_in_memory};
use tiletopia_core::spatial::enu_to_ecef_matrix;
use tiletopia_ingest::ifc_elements::{
    ExtractedElement, ModelOrigin, PropertyValue, extract_elements_from_scan,
};
use tiletopia_ingest::ifc_reader::{IfcElements, read_elements_with_progress};
use wasm_bindgen::prelude::*;

#[cfg(target_family = "wasm")]
mod cpp_allocator;

const MOST_MESH_BYTES: u64 = 2_500_000_000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Element {
    id: String,
    class: String,
    name: Option<String>,
    storey: Option<String>,
    properties: Vec<Property>,
}

#[derive(Serialize)]
struct Property {
    key: String,
    value: String,
}

impl From<ExtractedElement> for Element {
    fn from(element: ExtractedElement) -> Self {
        let properties = element
            .properties
            .into_iter()
            .map(|property| {
                let value = match property.value {
                    PropertyValue::Text(text) => text,
                    PropertyValue::Number(number) => number.to_string(),
                    PropertyValue::Boolean(boolean) => boolean.to_string(),
                };
                Property {
                    key: property.key,
                    value: match property.units {
                        Some(units) => format!("{value} {units}"),
                        None => value,
                    },
                }
            })
            .collect();
        Self {
            id: element.global_id,
            class: element.class,
            name: element.name,
            storey: element.storey,
            properties,
        }
    }
}

#[wasm_bindgen]
pub struct IfcModel {
    tileset: String,
    elements: String,
    glb_by_uri: BTreeMap<String, Vec<u8>>,
    missing_geometry: Option<String>,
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
pub fn open_ifc(source: Vec<u8>, on_progress: &js_sys::Function) -> Result<IfcModel, JsError> {
    model_of(source, |step, fraction_done| {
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

fn model_of(
    source: Vec<u8>,
    mut on_progress: impl FnMut(Step, Option<f64>),
) -> Result<IfcModel, String> {
    let IfcElements {
        meshes,
        dropped,
        scan,
    } = read_elements_with_progress(&source, MOST_MESH_BYTES, |fraction_meshed| {
        on_progress(Step::Shapes, Some(fraction_meshed));
    })
    .map_err(|error| error.to_string())?;
    if meshes.is_empty() {
        return Err(dropped
            .summary()
            .unwrap_or_else(|| "the IFC has no element with geometry".to_string()));
    }

    on_progress(Step::Properties, None);
    let mut elements = Vec::new();
    let unplaced = ModelOrigin {
        longitude: 0.0,
        latitude: 0.0,
        height: 0.0,
        x_axis_from_east_radians: 0.0,
    };
    extract_elements_from_scan(&source, &scan, &HashMap::new(), unplaced, None, |element| {
        elements.push(Element::from(element));
        Ok(())
    })
    .map_err(|error| error.to_string())?;
    drop(scan);
    drop(source);

    on_progress(Step::Tiles, None);
    let mut bounds = Aabb::empty();
    for position in meshes.iter().flat_map(|mesh| &mesh.positions) {
        bounds.expand_point(*position);
    }
    let meshes: Vec<mesh_tiler::MeshData> = meshes.into_iter().map(Into::into).collect();
    let tiles = tile_meshes_in_memory(
        &meshes,
        &MeshTilingConfig {
            root_transform: Some(transform_to_null_island(bounds.center())),
            content_y_up: true,
            mesh_compression: MeshCompression::Meshopt,
            ..Default::default()
        },
    )
    .map_err(|error| error.to_string())?;
    Ok(IfcModel {
        tileset: serde_json::to_string(&tiles.tileset).map_err(|error| error.to_string())?,
        elements: serde_json::to_string(&elements).map_err(|error| error.to_string())?,
        glb_by_uri: tiles.glb_by_uri,
        missing_geometry: dropped.summary(),
    })
}

fn transform_to_null_island(center: [f64; 3]) -> [f64; 16] {
    let mut transform = enu_to_ecef_matrix(0.0, 0.0, 0.0);
    for axis in 0..3 {
        let moved: f64 = (0..3)
            .map(|column| transform[4 * column + axis] * center[column])
            .sum();
        transform[12 + axis] -= moved;
    }
    transform
}

#[cfg(test)]
mod tests {
    use super::{Step, model_of};
    use serde_json::Value;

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
#4=IFCBUILDINGSTOREY('0Storey000000000000000',$,'Ground floor',$,$,$,$,$,.ELEMENT.,0.);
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

    #[test]
    fn a_wall_has_its_properties_and_a_tile_centred_on_the_placement() {
        let model = model_of(WALL_FAR_FROM_ZERO_IFC.as_bytes().to_vec(), |_, _| {}).unwrap();

        let elements: Vec<Value> = serde_json::from_str(&model.elements).unwrap();
        let wall = elements
            .iter()
            .find(|element| element["id"] == "0Wall00000000000000000")
            .expect("the wall is listed");
        assert_eq!(wall["class"], "IfcWall");
        assert_eq!(wall["name"], "Front wall");
        assert_eq!(wall["storey"], "Ground floor");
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
        assert!((center[0] - 155_000.0).abs() < 0.01, "{center:?}");
        let world: [f64; 3] = std::array::from_fn(|axis| {
            let rotated: f64 = (0..3)
                .map(|column| number(&root["transform"][4 * column + axis]) * center[column])
                .sum();
            rotated + number(&root["transform"][12 + axis])
        });
        assert!((world[0] - 6_378_137.0).abs() < 0.01, "{world:?}");
        assert!(world[1].abs() < 0.01 && world[2].abs() < 0.01, "{world:?}");
    }

    #[test]
    fn a_file_that_is_not_an_ifc_is_refused() {
        let reason = model_of(b"%PDF-1.7".to_vec(), |_, _| {}).err().unwrap();
        assert!(!reason.is_empty());
    }

    #[test]
    fn progress_rises_to_one_for_shapes_then_reaches_properties_and_tiles() {
        let mut fractions_meshed = Vec::new();
        let mut later_steps = Vec::new();
        model_of(
            WALL_FAR_FROM_ZERO_IFC.as_bytes().to_vec(),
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
