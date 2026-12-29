use uuid::Uuid;

use crate::model_versions::base_asset_id_of;
use crate::{AppState, Asset};

#[derive(Clone, Copy)]
pub(crate) enum SavedOn {
    Model { base_asset_id: Uuid },
    CombinedModel { id: Uuid },
}

#[derive(Clone, Copy)]
pub(crate) struct TableNames {
    pub(crate) of_models: &'static str,
    pub(crate) of_combined_models: &'static str,
}

impl SavedOn {
    pub(crate) async fn model_of(state: &AppState, asset: &Asset) -> Result<Self, sqlx::Error> {
        let base_asset_id = base_asset_id_of(&state.db, asset.id).await?;
        Ok(Self::Model { base_asset_id })
    }

    pub(crate) fn table(self, names: TableNames) -> &'static str {
        match self {
            Self::Model { .. } => names.of_models,
            Self::CombinedModel { .. } => names.of_combined_models,
        }
    }

    pub(crate) fn id_column(self) -> &'static str {
        match self {
            Self::Model { .. } => "base_asset_id",
            Self::CombinedModel { .. } => "combined_model_id",
        }
    }

    pub(crate) fn id(self) -> String {
        match self {
            Self::Model { base_asset_id: id } | Self::CombinedModel { id } => id.to_string(),
        }
    }
}
