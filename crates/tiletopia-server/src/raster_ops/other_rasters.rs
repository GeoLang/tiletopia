use std::collections::HashMap;
use std::path::Path;

use axum::http::StatusCode;
use geoplumb::caps::ValueKind;
use geoplumb_server::raster_op::{
    OpRasters, OtherSource, other_rasters_of_op, value_kind_of_input, works_on_single_cells,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Refusal, StoredInput, asset_input, classes, open_raster};
use crate::AppState;
use crate::auth::Claims;
use crate::elevation::DemFile;

const TERRAIN: &str = "terrain";
const MOST_OTHER_RASTERS: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredOther {
    // as in the settings of the op
    id: String,
    raster: StoredInput,
    metres_per_height_unit: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredRasters {
    pub(super) input: StoredInput,
    others: Vec<StoredOther>,
}

impl StoredRasters {
    pub(super) async fn of_request(
        state: &AppState,
        claims: &Claims,
        input: StoredInput,
        op: &Value,
    ) -> Result<StoredRasters, Refusal> {
        let refuse = |reason: String| Refusal::new(StatusCode::BAD_REQUEST, reason);
        let mut needed = other_rasters_of_op(op).map_err(refuse)?;
        needed.sort_by(|one, other| one.id.cmp(&other.id));
        needed.dedup_by(|one, other| one.id == other.id);
        if needed.len() > MOST_OTHER_RASTERS {
            return Err(refuse(format!(
                "the op names {} other rasters, and the most is {MOST_OTHER_RASTERS}",
                needed.len()
            )));
        }
        let mut others = Vec::with_capacity(needed.len());
        for other in needed {
            if other.id == TERRAIN {
                if other.value_kind == ValueKind::Categorical {
                    return Err(refuse(
                        "terrain has heights, and this op reads a raster of classes".to_string(),
                    ));
                }
                others.push(StoredOther {
                    id: other.id,
                    // known when the op's grid is
                    raster: StoredInput::Terrain { files: Vec::new() },
                    metres_per_height_unit: None,
                });
                continue;
            }
            let id: Uuid = other
                .id
                .parse()
                .map_err(|_| refuse(format!("{:?} is not the id of a raster", other.id)))?;
            let named = asset_input(state, id, claims).await?;
            others.push(StoredOther {
                id: other.id,
                raster: named.stored,
                metres_per_height_unit: named.metres_per_height_unit,
            });
        }
        Ok(StoredRasters { input, others })
    }

    fn all(&self) -> impl Iterator<Item = &StoredInput> {
        std::iter::once(&self.input).chain(self.others.iter().map(|other| &other.raster))
    }

    pub(super) fn has_terrain(&self) -> bool {
        self.terrain_files().is_some()
    }

    pub(super) fn terrain_files(&self) -> Option<&[DemFile]> {
        self.all().find_map(|raster| match raster {
            StoredInput::Terrain { files } => Some(files.as_slice()),
            _ => None,
        })
    }

    pub(super) fn with_terrain_files(mut self, found: &[DemFile]) -> StoredRasters {
        let others = self.others.iter_mut().map(|other| &mut other.raster);
        for raster in std::iter::once(&mut self.input).chain(others) {
            if let StoredInput::Terrain { files } = raster {
                *files = found.to_vec();
            }
        }
        self
    }

    pub(super) fn open(&self, data_dir: &Path, op: &Value) -> Result<OpRasters, String> {
        let on_single_cells = works_on_single_cells(op);
        let kinds: HashMap<String, ValueKind> = other_rasters_of_op(op)?
            .into_iter()
            .map(|needed| (needed.id, needed.value_kind))
            .collect();
        let others = self
            .others
            .iter()
            .map(|other| {
                let source =
                    open_raster(data_dir, &other.raster, kinds[&other.id], on_single_cells)
                        .map_err(|reason| format!("raster {}: {reason}", other.id))?;
                let source = OtherSource {
                    source,
                    metres_per_height_unit: other.metres_per_height_unit,
                };
                Ok((other.id.clone(), source))
            })
            .collect::<Result<_, String>>()?;
        let input = open_raster(
            data_dir,
            &self.input,
            value_kind_of_input(op)?,
            on_single_cells,
        )?;
        let known = classes::known_classes(data_dir, &self.input);
        Ok(OpRasters::new(input, others).with_known_classes(known))
    }
}

// the corners of an outline do not fit in a description
pub(super) fn described_op(op: &Value) -> Value {
    const MOST_CHARACTERS: usize = 200;
    let mut described = op.clone();
    for setting in described
        .as_object_mut()
        .into_iter()
        .flat_map(|settings| settings.values_mut())
    {
        if let Value::Array(entries) = setting
            && json!(entries).to_string().len() > MOST_CHARACTERS
        {
            *setting = json!(format!("{} entries", entries.len()));
        }
    }
    described
}
