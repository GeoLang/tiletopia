use std::sync::Arc;

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::Json,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiletopia_core::spatial::geodetic_to_ecef;
use tiletopia_ingest::ifc_elements::{ModelOrigin, ecef_to_geodetic};
use tiletopia_ingest::mesh_snap::{Snap, SnapMode, SnapRequest, SnappedGeometry};

use crate::AppState;
use crate::element_store::{GeographicPoint, load_snap_mesh, model_origin, stored_element_id};
use crate::elements::{
    ElementReader, ION_PATH_PREFIXES, element_error, element_not_found, open_readable_store,
    run_past_disconnect, server_failure, store_error,
};
use crate::ion_compat::IonError;
use crate::job_queue::model_to_ecef;

pub fn snap_routes() -> Router<Arc<AppState>> {
    ION_PATH_PREFIXES
        .into_iter()
        .fold(Router::new(), |routes, prefix| {
            routes
                .route(&format!("{prefix}/assets/{{id}}/ecef"), get(ecef))
                .route(
                    &format!("{prefix}/assets/{{id}}/elements/{{element_id}}/snap"),
                    post(snap),
                )
        })
}

pub(crate) struct ModelFrame {
    to_ecef: [f64; 16],
}

impl ModelFrame {
    pub(crate) fn at(origin: ModelOrigin) -> Self {
        ModelFrame {
            to_ecef: model_to_ecef(origin),
        }
    }

    pub(crate) fn ecef_of(&self, point: [f64; 3]) -> [f64; 3] {
        std::array::from_fn(|row| {
            self.to_ecef[12 + row]
                + (0..3)
                    .map(|column| self.to_ecef[4 * column + row] * point[column])
                    .sum::<f64>()
        })
    }

    pub(crate) fn place(&self, point: [f64; 3]) -> GeographicPoint {
        let (latitude, longitude, height) = ecef_to_geodetic(self.ecef_of(point));
        GeographicPoint {
            longitude: longitude.to_degrees(),
            latitude: latitude.to_degrees(),
            height,
        }
    }

    pub(crate) fn local(&self, point: &GeographicPoint) -> [f64; 3] {
        self.local_of_ecef(geodetic_to_ecef(
            point.latitude.to_radians(),
            point.longitude.to_radians(),
            point.height,
        ))
    }

    pub(crate) fn local_of_ecef(&self, ecef: [f64; 3]) -> [f64; 3] {
        std::array::from_fn(|column| {
            (0..3)
                .map(|row| self.to_ecef[4 * column + row] * (ecef[row] - self.to_ecef[12 + row]))
                .sum()
        })
    }
}

async fn ecef(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<Value>, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    run_past_disconnect(store, |mut connection| async move {
        let origin = model_origin(&mut connection).await.map_err(store_error)?;
        let to_ecef = model_to_ecef(origin);
        let rows: [[f64; 4]; 4] =
            std::array::from_fn(|row| std::array::from_fn(|column| to_ecef[4 * column + row]));
        Ok(Json(json!({ "ecefTransform": rows })))
    })
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapBody {
    test_point: GeographicPoint,
    close_point: Option<GeographicPoint>,
    world_to_view: Option<[[f64; 4]; 4]>,
    snap_aperture: Option<f64>,
    snap_mode: Option<i64>,
}

const NEAREST: i64 = 1;
const ORIGIN: i64 = 16;
const IDENTITY: [[f64; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn bad_request(message: impl Into<String>) -> IonError {
    element_error(StatusCode::BAD_REQUEST, "BadRequest", message)
}

fn parsed_mode(snap_mode: i64) -> Result<SnapMode, IonError> {
    match snap_mode {
        NEAREST => Ok(SnapMode::Nearest),
        2 => Ok(SnapMode::NearestKeyPoint),
        4 => Ok(SnapMode::Midpoint),
        8 => Ok(SnapMode::Center),
        32 => Ok(SnapMode::Bisector),
        64 => Ok(SnapMode::Intersection),
        ORIGIN => Err(bad_request(
            "snapMode 16 (origin) is not supported: elements are stored as triangles, which have no origin",
        )),
        other => Err(bad_request(format!(
            "snapMode {other} is not one of 1, 2, 4, 8, 32 and 64"
        ))),
    }
}

fn checked_point(name: &str, point: &GeographicPoint) -> Result<(), IonError> {
    let is_on_earth = (-180.0..=180.0).contains(&point.longitude)
        && (-90.0..=90.0).contains(&point.latitude)
        && point.height.is_finite();
    if is_on_earth {
        return Ok(());
    }
    Err(bad_request(format!(
        "{name} takes a longitude from -180 to 180, a latitude from -90 to 90 and a height in metres"
    )))
}

fn parsed_body(bytes: &[u8]) -> Result<(SnapBody, SnapMode), IonError> {
    if bytes.is_empty() {
        return Err(bad_request("Request body is required"));
    }
    let mut body: SnapBody = serde_json::from_slice(bytes)
        .map_err(|error| bad_request(format!("the request body does not parse: {error}")))?;
    checked_point("testPoint", &body.test_point)?;
    if let Some(close_point) = &body.close_point {
        checked_point("closePoint", close_point)?;
    }
    if body.snap_aperture.is_some_and(|aperture| aperture < 0.0) {
        return Err(bad_request("snapAperture is negative"));
    }
    body.world_to_view = body.world_to_view.filter(|rows| *rows != IDENTITY);
    let mode = parsed_mode(body.snap_mode.unwrap_or(NEAREST))?;
    Ok((body, mode))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapAnswer {
    status: u8,
    snap_mode: i64,
    heat: u8,
    geom_type: u8,
    parent_geom_type: u8,
    hit_point: GeographicPoint,
    snap_point: GeographicPoint,
    #[serde(skip_serializing_if = "Option::is_none")]
    normal: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    curve: Option<Value>,
}

impl SnapAnswer {
    // the numbers are iTwin.js's SnapStatus, SnapHeat, HitGeomType and HitParentGeomType, which cesiumjs repeats
    const SUCCESS: u8 = 0;
    const HEAT_NOT_IN_RANGE: u8 = 1;
    const HEAT_IN_RANGE: u8 = 2;
    const SEGMENT: u8 = 2;
    const ARC: u8 = 4;
    const SURFACE: u8 = 5;
    const PARENT_MESH: u8 = 4;

    fn new(snap: &Snap, snap_mode: i64, frame: &ModelFrame) -> Self {
        let (geom_type, curve) = match snap.geometry {
            SnappedGeometry::Segment(ends) => (
                Self::SEGMENT,
                Some(json!({ "lineSegment": ends.map(|end| frame.place(end)) })),
            ),
            SnappedGeometry::Arc {
                center,
                radius,
                start,
                middle,
                end,
            } => (
                Self::ARC,
                Some(json!({ "arc": {
                    "center": frame.place(center),
                    "radius": radius,
                    "start": frame.place(start),
                    "middle": frame.place(middle),
                    "end": frame.place(end),
                } })),
            ),
            SnappedGeometry::Surface => (Self::SURFACE, None),
        };
        Self {
            status: Self::SUCCESS,
            snap_mode,
            heat: match snap.is_within_aperture {
                true => Self::HEAT_IN_RANGE,
                false => Self::HEAT_NOT_IN_RANGE,
            },
            geom_type,
            parent_geom_type: Self::PARENT_MESH,
            hit_point: frame.place(snap.hit_point),
            snap_point: frame.place(snap.point),
            normal: snap
                .normal
                .map(|[x, y, z]| json!({ "x": x, "y": y, "z": z })),
            curve,
        }
    }
}

async fn snap(
    State(state): State<Arc<AppState>>,
    Path((id, element_id)): Path<(String, String)>,
    reader: Result<ElementReader, StatusCode>,
    body: Bytes,
) -> Result<Json<SnapAnswer>, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    let (body, mode) = parsed_body(&body)?;

    run_past_disconnect(store, move |mut connection| async move {
        // cesiumjs takes only a message that includes "No snap possible" as no snap, and raises on any other 400
        let no_snap = |reason: &str| {
            bad_request(format!(
                "Snap failed for element {element_id}: No snap possible for this element ({reason})"
            ))
        };
        if stored_element_id(&mut connection, &element_id)
            .await
            .map_err(store_error)?
            .is_none()
        {
            return Err(element_not_found(&id, &element_id));
        }
        let mesh = load_snap_mesh(&mut connection, &element_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| no_snap("it has no geometry of its own"))?;
        let frame = ModelFrame::at(model_origin(&mut connection).await.map_err(store_error)?);
        drop(connection);
        let test_point = frame.local(&body.test_point);
        let request = SnapRequest {
            mode,
            test_point,
            close_point: body
                .close_point
                .as_ref()
                .map_or(test_point, |point| frame.local(point)),
            world_to_view: body.world_to_view,
            aperture: body.snap_aperture,
        };
        let snapped = tokio::task::spawn_blocking(move || mesh.snap(&request))
            .await
            .map_err(|error| server_failure("the snap could not be computed", error))?
            .ok_or_else(|| {
                no_snap("the test point is too far from it, or it has no point of this snapMode")
            })?;
        let snap_mode = body.snap_mode.unwrap_or(NEAREST);
        Ok(Json(SnapAnswer::new(&snapped, snap_mode, &frame)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiletopia_ingest::ifc_elements::ModelOrigin;

    #[test]
    fn a_point_comes_back_from_the_globe_within_a_micrometre() {
        for (longitude, latitude, height) in [
            (-79.3871, 43.6426, 76.0),
            (179.9999, -89.0, 0.0),
            (6.5, 0.0, 3000.0),
        ] {
            let frame = ModelFrame {
                to_ecef: model_to_ecef(ModelOrigin {
                    longitude,
                    latitude,
                    height,
                    x_axis_from_east_radians: 0.7,
                    model_point: [0.0; 3],
                }),
            };
            let point = [812.5, -430.25, 96.125];
            let back = frame.local(&frame.place(point));
            for axis in 0..3 {
                assert!((back[axis] - point[axis]).abs() < 1e-6, "{back:?}");
            }
        }
    }

    #[test]
    fn unusable_requests_are_refused_by_reason() {
        let point = r#"{"longitude":10,"latitude":20,"height":0}"#;
        for (body, reason) in [
            (String::new(), "Request body is required"),
            ("{".to_string(), "does not parse"),
            ("{}".to_string(), "testPoint"),
            (
                r#"{"testPoint":{"longitude":10,"latitude":200,"height":0}}"#.to_string(),
                "latitude from -90 to 90",
            ),
            (
                format!(r#"{{"testPoint":{point},"worldToView":[[1,0,0,0]]}}"#),
                "does not parse",
            ),
            (
                format!(r#"{{"testPoint":{point},"snapAperture":-1}}"#),
                "snapAperture",
            ),
            (
                format!(r#"{{"testPoint":{point},"snapMode":16}}"#),
                "16 (origin)",
            ),
            (
                format!(r#"{{"testPoint":{point},"snapMode":3}}"#),
                "snapMode 3",
            ),
        ] {
            let (status, answer) = parsed_body(body.as_bytes()).unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(answer.0["code"], "BadRequest");
            let message = answer.0["message"].as_str().unwrap();
            assert!(message.contains(reason), "{body}: {message}");
        }
    }
}
