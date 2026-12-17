use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Router,
    extract::{Path as RoutePath, Query, State},
    http::{HeaderMap, StatusCode},
    response::Json,
    routing::get,
};
use serde::Deserialize;
use tiletopia_ingest::IngestError;
use tiletopia_ingest::mesh_section::{Axis, Section, section_of, section_on_plane, unit};

use crate::dxf_export::{mesh_read_failure, mesh_source, read_meshes_in_tileset_frame};
use crate::element_store::{classes_by_global_id, open_store};
use crate::elements::{element_error, invalid_parameter, permitted_asset, server_failure};
use crate::ion_compat::IonError;
use crate::{AppState, may_view_asset};

pub fn section_routes() -> Router<Arc<AppState>> {
    Router::new().route("/v1/assets/{id}/section", get(get_section))
}

#[derive(Debug, Deserialize)]
struct SectionParameters {
    axis: Option<String>,
    position: Option<String>,
    nx: Option<String>,
    ny: Option<String>,
    nz: Option<String>,
    offset: Option<String>,
}

pub(crate) fn parsed_axis(raw: Option<&str>) -> Result<Axis, IonError> {
    match raw {
        Some("x") => Ok(Axis::X),
        Some("y") => Ok(Axis::Y),
        Some("z") => Ok(Axis::Z),
        Some(other) => Err(invalid_parameter(format!(
            "axis {other:?} is not x, y or z"
        ))),
        None => Err(invalid_parameter("axis is required, one of x, y or z")),
    }
}

pub(crate) fn parsed_position(raw: Option<&str>) -> Result<f64, IonError> {
    let raw = raw.ok_or_else(|| invalid_parameter("position is required, in metres"))?;
    raw.parse::<f64>()
        .ok()
        .filter(|position| position.is_finite())
        .ok_or_else(|| invalid_parameter(format!("position {raw:?} is not a finite number")))
}

pub(crate) fn not_ifc_section(id: &str, extension: &str) -> IonError {
    element_error(
        StatusCode::NOT_FOUND,
        "ASSET_HAS_NO_MESH_SOURCE",
        format!(
            "asset {id}'s source is a .{extension}, and only an IFC has element ids to section"
        ),
    )
}

fn parsed_plane(parameters: &SectionParameters) -> Result<Option<([f64; 3], f64)>, IonError> {
    let given = [
        parameters.nx.as_deref(),
        parameters.ny.as_deref(),
        parameters.nz.as_deref(),
        parameters.offset.as_deref(),
    ];
    if given.iter().all(Option::is_none) {
        return Ok(None);
    }
    if parameters.axis.is_some() || parameters.position.is_some() {
        return Err(invalid_parameter(
            "a plane given by nx, ny, nz and offset takes no axis or position",
        ));
    }
    if given.iter().any(Option::is_none) {
        return Err(invalid_parameter(
            "a plane takes nx, ny, nz and offset together",
        ));
    }
    let number = |raw: &str, name: &str| {
        raw.parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .ok_or_else(|| invalid_parameter(format!("{name} {raw:?} is not a finite number")))
    };
    let normal = [
        number(given[0].expect("nx is present"), "nx")?,
        number(given[1].expect("ny is present"), "ny")?,
        number(given[2].expect("nz is present"), "nz")?,
    ];
    let offset = number(given[3].expect("offset is present"), "offset")?;
    if unit(normal).is_none() {
        return Err(invalid_parameter("the plane normal has no direction"));
    }
    Ok(Some((normal, offset)))
}

async fn get_section(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
    Query(parameters): Query<SectionParameters>,
) -> Result<Json<Section>, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_view_asset).await?;
    let plane = parsed_plane(&parameters)?;
    let axis_cut = match plane {
        Some(_) => None,
        None => Some((
            parsed_axis(parameters.axis.as_deref())?,
            parsed_position(parameters.position.as_deref())?,
        )),
    };
    let source = mesh_source(&state, &asset, &id).await?;
    if source.extension != "ifc" {
        return Err(not_ifc_section(&id, &source.extension));
    }

    let store = open_store(&state.data_dir.join(asset.id.to_string()))
        .await
        .map_err(|error| server_failure("the element store could not be opened", error))?;
    let classes = match store {
        Some(mut connection) => classes_by_global_id(&mut connection)
            .await
            .map_err(|error| server_failure("the element classes could not be read", error))?,
        None => HashMap::new(),
    };

    // the mesh readers hold the whole model in memory, the same load an upload's preparation budgets for
    let build_slot = state.elevation_store.build_slot().await;
    let section = tokio::task::spawn_blocking(move || {
        let _build_slot = build_slot;
        let mut meshes = read_meshes_in_tileset_frame(&source.job, &source.extension)?;
        for mesh in &mut meshes {
            let class = mesh.asset_id.as_deref().and_then(|id| classes.get(id));
            mesh.class = class.cloned();
        }
        Ok::<_, IngestError>(match (plane, axis_cut) {
            (Some((normal, offset)), _) => section_on_plane(&meshes, normal, offset),
            (None, Some((axis, position))) => section_of(&meshes, axis, position),
            (None, None) => unreachable!("a missing plane asks for an axis"),
        })
    })
    .await
    .map_err(|error| server_failure("the section could not be computed", error))?
    .map_err(|error| mesh_read_failure(&id, "the section could not be computed", error))?;
    Ok(Json(section))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plane_with_an_axis_or_a_position_is_refused() {
        let plane = |axis: Option<&str>, position: Option<&str>| SectionParameters {
            axis: axis.map(str::to_string),
            position: position.map(str::to_string),
            nx: Some("0".to_string()),
            ny: Some("0".to_string()),
            nz: Some("1".to_string()),
            offset: Some("1".to_string()),
        };
        assert!(parsed_plane(&plane(None, None)).unwrap().is_some());
        for parameters in [
            plane(Some("z"), None),
            plane(None, Some("1")),
            plane(Some("x"), Some("2")),
        ] {
            let refusal = parsed_plane(&parameters).unwrap_err();
            assert_eq!(refusal.0, StatusCode::BAD_REQUEST);
            assert_eq!(refusal.1.0["code"], "INVALID_PARAMETER");
        }
    }
}
