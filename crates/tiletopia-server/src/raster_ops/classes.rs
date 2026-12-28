use std::path::Path;

use geoplumb_server::raster_op::{ClassName, KnownClasses};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{REQUEST_FILE, StoredInput, StoredJob, StoredWork};
use crate::analysis::category_color;
use crate::imagery;

// of a summary with the area of each class, as the tiles are drawn
pub(super) fn add_colors(summary: &mut Value) {
    let Some(areas) = summary["areas"].as_array_mut() else {
        return;
    };
    for area in areas {
        if let Some(class) = area["value"].as_f64() {
            let [red, green, blue, _] = category_color(class);
            area["color"] = json!(format!("#{red:02x}{green:02x}{blue:02x}"));
        }
    }
}

pub(super) fn known_classes(data_dir: &Path, input: &StoredInput) -> KnownClasses {
    let StoredInput::Imagery(asset) = input else {
        return KnownClasses::default();
    };
    KnownClasses {
        names: names_of(data_dir, *asset),
        examples: examples_of(data_dir, *asset),
    }
}

fn names_of(data_dir: &Path, asset: Uuid) -> Vec<ClassName> {
    let summary = imagery::op_summary(&data_dir.join(asset.to_string()));
    let areas = summary
        .as_ref()
        .and_then(|summary| summary["areas"].as_array());
    let named = areas.into_iter().flatten().filter_map(|area| {
        Some(ClassName {
            value: area["value"].as_f64()?,
            name: area["name"].as_str()?.to_string(),
        })
    });
    named.collect()
}

// those of the land cover map that the raster is or was made from, as long as the rasters between are there
fn examples_of(data_dir: &Path, asset: Uuid) -> Option<Value> {
    let asset_dir = data_dir.join(asset.to_string());
    // an upload has files of its user in the same directory
    imagery::op_summary(&asset_dir)?;
    let stored = StoredJob::read(&asset_dir.join("input").join(REQUEST_FILE)).ok()?;
    let StoredWork::Op {
        rasters,
        mut request,
    } = stored.work
    else {
        return None;
    };
    if request.op["kind"] == "land_cover" {
        return Some(request.op["examples"].take());
    }
    match rasters.input {
        StoredInput::Imagery(input) => examples_of(data_dir, input),
        _ => None,
    }
}
