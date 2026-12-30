use std::collections::{BTreeMap, BTreeSet};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::sync::{Arc, Mutex as BlockingMutex};

use axum::extract::{DefaultBodyLimit, Path as RoutePath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use axum::routing::{delete, get, post};
use axum::{Extension, Router, middleware};
use geoplumb::Crs;
use geoplumb::elements::projected_envelope;
use geoplumb::elements::raw_scene::RawScene;
use geoplumb::elements::sensor_ortho::SceneProduct;
use geoplumb::elements::sentinel1::{
    Backscatter, Polarisation, ProductLocation, Sentinel1Bands, Sentinel1Product, Sentinel1Scene,
};
use geoplumb::resample::Kernel;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use terrano_core::SampleFormat;
use uuid::Uuid;

use crate::asset_failure::AssetFailure;
use crate::asset_files::{files_below, refuse_full_disk};
use crate::audit::AuditedResource;
use crate::past_disconnect::run_past_disconnect;
use crate::photogrammetry::placement::utm_epsg_at;
use crate::raster_ops::{BusyUsers, OnlyTurnOfUser, Refusal};
use crate::scratch_files::UploadDir;
use crate::upload::{
    MAX_UPLOAD_BYTES, UploadMultipart, checked_file_name, lowercase_extension, write_field,
};
use crate::user_storage::{StorageClaim, directory_bytes};
use crate::zip_unpack::unpack_zip;
use crate::{AppState, users};

mod image_tiles;
mod ortho;

pub(crate) use ortho::{SceneWork, longest_run, run_behind_other_work};

pub(crate) const SCENE_FORMAT: &str = "raw-scene";
const SCENES_DIRECTORY: &str = "raw_scenes";
const FILES_DIRECTORY: &str = "files";
const DESCRIPTION_FILE: &str = "scene.json";
const MOST_SCENES_PER_USER: usize = 4;
const KEPT_AFTER_LAST_USE: SignedDuration = SignedDuration::from_hours(48);
const MOST_IMAGES: usize = 24;
// geoplumb reads a DIM, an IMD or an RPC file into memory, and the largest real ones have 1 MiB
const MOST_METADATA_BYTES: u64 = 16 << 20;
const PIXEL_EXTENSIONS: [&str; 3] = ["tif", "tiff", "jp2"];
const SAFE_MANIFEST: &str = "manifest.safe";

pub fn raw_scene_routes() -> Router<Arc<AppState>> {
    let write_routes = Router::new()
        .merge(
            Router::new()
                .route("/api/v1/scenes", post(upload_scene))
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/api/v1/scenes/{id}", delete(delete_scene))
        .route(
            "/api/v1/scenes/{id}/orthorectify",
            post(ortho::orthorectify),
        )
        .layer(middleware::from_fn(users::require_editor));
    Router::new()
        .route("/api/v1/scenes", get(list_scenes))
        .merge(write_routes)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum ProductFormat {
    GeoTiff,
    Dimap,
    Til,
    Sentinel1 { polarisations: Vec<Polarisation> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SceneImage {
    // the path of the file that describes the image, inside the upload, and for radar its directory and polarisations
    name: String,
    format: ProductFormat,
    columns: usize,
    rows: usize,
    bands: u16,
    is_whole_numbers: bool,
    // of a value of the result
    bytes_per_sample: u64,
    declares_nodata: bool,
    colour_bands: Option<[usize; 3]>,
    // the pixels of a file that are decoded together
    block_columns: usize,
    block_rows: usize,
    has_overviews: bool,
    epsg: u32,
    // the ground in the coordinates of epsg: west, south, east and north
    extent: [f64; 4],
    cell_size: f64,
    bounds_degrees: [f64; 4],
}

impl ProductFormat {
    fn product(&self, files: &Path, image: &str) -> SceneProduct {
        let path = files.join(image);
        match self {
            ProductFormat::GeoTiff => SceneProduct::GeoTiff(path),
            ProductFormat::Dimap => SceneProduct::Dimap(path),
            ProductFormat::Til => SceneProduct::Til(path),
            ProductFormat::Sentinel1 { polarisations } => SceneProduct::Sentinel1(Sentinel1Scene {
                location: ProductLocation::Directory(path.with_file_name("")),
                bands: Sentinel1Bands {
                    polarisations: polarisations.clone(),
                    // the ready images of the same satellites are gamma nought too
                    backscatter: Backscatter::Gamma0,
                    remove_noise: true,
                },
                orbit: None,
            }),
        }
    }

    fn polarisations(&self) -> Option<&[Polarisation]> {
        match self {
            ProductFormat::Sentinel1 { polarisations } => Some(polarisations),
            _ => None,
        }
    }

    fn kernel(&self) -> Kernel {
        match self {
            // cubic weights below 0 give powers below 0 beside a bright roof
            ProductFormat::Sentinel1 { .. } => Kernel::Bilinear,
            _ => Kernel::Cubic,
        }
    }

    fn widest_scene_metres(&self) -> f64 {
        match self {
            ProductFormat::Sentinel1 { .. } => 1_000_000.0,
            // some tens of km, and a wrong RPC can put it over a continent
            _ => 200_000.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredScene {
    id: Uuid,
    owner: String,
    name: String,
    uploaded_at: Timestamp,
    last_used_at: Timestamp,
    images: Vec<SceneImage>,
    unusable: Vec<String>,
}

impl StoredScene {
    fn answer(&self) -> Value {
        let images: Vec<Value> = self
            .images
            .iter()
            .map(|image| {
                json!({
                    "name": image.name,
                    "columns": image.columns,
                    "rows": image.rows,
                    "bands": image.bands,
                    "polarisations": image.format.polarisations(),
                    "cell_size": image.cell_size,
                    "bounds": image.bounds_degrees,
                })
            })
            .collect();
        json!({
            "id": self.id,
            "name": self.name,
            "uploaded_at": self.uploaded_at,
            "deleted_at": self.last_used_at + KEPT_AFTER_LAST_USE,
            "images": images,
            "unusable": self.unusable,
        })
    }

    fn write(&self, scene_directory: &Path) -> Result<(), String> {
        let text = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        // a list of the scenes reads the file while a run writes the time of its use
        let unfinished = scene_directory.join(format!("{}.json", Uuid::new_v4()));
        std::fs::write(&unfinished, text)
            .and_then(|()| std::fs::rename(&unfinished, scene_directory.join(DESCRIPTION_FILE)))
            .map_err(|error| error.to_string())
    }
}

fn scenes_root(data_dir: &Path) -> PathBuf {
    data_dir.join(SCENES_DIRECTORY)
}

fn scene_directory(data_dir: &Path, id: Uuid) -> PathBuf {
    scenes_root(data_dir).join(id.to_string())
}

fn scene_files(data_dir: &Path, id: Uuid) -> PathBuf {
    scene_directory(data_dir, id).join(FILES_DIRECTORY)
}

fn stored_scenes(data_dir: &Path) -> Result<Vec<StoredScene>, String> {
    let entries = match std::fs::read_dir(scenes_root(data_dir)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut scenes = Vec::new();
    for entry in entries {
        let description = entry
            .map_err(|error| error.to_string())?
            .path()
            .join(DESCRIPTION_FILE);
        let text = match std::fs::read(&description) {
            Ok(text) => text,
            // deleted since the directory was listed
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", description.display())),
        };
        let scene: StoredScene = serde_json::from_slice(&text)
            .map_err(|error| format!("{}: {error}", description.display()))?;
        scenes.push(scene);
    }
    scenes.sort_by_key(|scene| scene.uploaded_at);
    Ok(scenes)
}

pub(crate) fn bytes_by_owner(
    data_dir: &Path,
    only_owner: Option<&str>,
) -> Result<BTreeMap<String, u64>, String> {
    let mut bytes_by_owner = BTreeMap::new();
    for scene in stored_scenes(data_dir)? {
        if only_owner.is_some_and(|owner| owner != scene.owner) {
            continue;
        }
        let bytes = directory_bytes(&scene_directory(data_dir, scene.id), &[])
            .map_err(|error| error.to_string())?;
        *bytes_by_owner.entry(scene.owner).or_default() += bytes;
    }
    Ok(bytes_by_owner)
}

fn unreadable(error: impl std::fmt::Display) -> Refusal {
    Refusal::server("the uploaded scenes could not be read", error)
}

async fn scenes_of(state: &AppState, owner: &str) -> Result<Vec<StoredScene>, Refusal> {
    let data_dir = state.data_dir.clone();
    let mut scenes = tokio::task::spawn_blocking(move || stored_scenes(&data_dir))
        .await
        .map_err(unreadable)?
        .map_err(unreadable)?;
    scenes.retain(|scene| scene.owner == owner);
    Ok(scenes)
}

async fn scene_of(state: &AppState, id: Uuid, owner: &str) -> Result<StoredScene, Refusal> {
    let scenes = scenes_of(state, owner).await?;
    scenes.into_iter().find(|scene| scene.id == id).ok_or_else(|| {
        Refusal::new(
            StatusCode::NOT_FOUND,
            "there is no such scene, it may have been deleted 48 hours after its last use: upload it again",
        )
    })
}

pub(crate) fn delete_unused_scenes(data_dir: &Path, now: Timestamp) -> Result<(), String> {
    for scene in stored_scenes(data_dir)? {
        if scene.last_used_at + KEPT_AFTER_LAST_USE > now {
            continue;
        }
        std::fs::remove_dir_all(scene_directory(data_dir, scene.id))
            .map_err(|error| format!("deleting the scene {} failed: {error}", scene.id))?;
    }
    Ok(())
}

async fn list_scenes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    let scenes = scenes_of(&state, &claims.sub).await?;
    let answers: Vec<Value> = scenes.iter().map(StoredScene::answer).collect();
    Ok(Json(json!({ "scenes": answers })))
}

async fn delete_scene(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    let scene = scene_of(&state, id, &claims.sub).await?;
    tokio::fs::remove_dir_all(scene_directory(&state.data_dir, scene.id))
        .await
        .map_err(|error| Refusal::server("the scene could not be deleted", error))?;
    Ok(StatusCode::NO_CONTENT)
}

// unpacking 4 GiB takes disk and a processor
static UPLOADING_USERS: BusyUsers = BlockingMutex::new(BTreeSet::new());

async fn upload_scene(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut multipart: UploadMultipart,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<Value>), Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    let turn = OnlyTurnOfUser::take(&UPLOADING_USERS, &claims.sub).ok_or_else(|| {
        Refusal::new(
            StatusCode::TOO_MANY_REQUESTS,
            "another scene of yours is being uploaded, send this one after it",
        )
    })?;
    if scenes_of(&state, &claims.sub).await?.len() >= MOST_SCENES_PER_USER {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            format!(
                "you have {MOST_SCENES_PER_USER} uploaded scenes, and that is the most: delete one first"
            ),
        ));
    }
    refuse_full_disk(&state.data_dir)
        .map_err(|reason| Refusal::new(StatusCode::INSUFFICIENT_STORAGE, reason))?;

    let claim = state.storage.claim_for_body(&claims.sub, &headers).await?;
    let not_stored = |error| Refusal::server("the scene could not be stored", error);
    let upload = UploadDir::new(&state.data_dir).await.map_err(not_stored)?;
    let refused = |(status, reason): (StatusCode, String)| Refusal::new(status, reason);
    let mut file_names = Vec::new();
    while let Some(mut field) = multipart.next_field().await.map_err(refused)? {
        if field.name() != Some("file") {
            continue;
        }
        let name = checked_file_name(field.file_name().unwrap_or_default()).map_err(refused)?;
        if file_names.contains(&name) {
            return Err(Refusal::new(
                StatusCode::BAD_REQUEST,
                format!("{name} is in the upload twice"),
            ));
        }
        let path = upload.path().join(FILES_DIRECTORY).join(&name);
        write_field(&mut field, &path, &claim)
            .await
            .map_err(refused)?;
        file_names.push(name);
    }
    let stored =
        run_past_disconnect(store_scene(state, claims.sub, upload, file_names, claim)).await;
    drop(turn);
    let scene = stored?;
    let audited = AuditedResource(scene.id.to_string());
    Ok((
        StatusCode::CREATED,
        Extension(audited),
        Json(scene.answer()),
    ))
}

async fn store_scene(
    state: Arc<AppState>,
    owner: String,
    upload: UploadDir,
    file_names: Vec<String>,
    claim: Arc<StorageClaim>,
) -> Result<StoredScene, Refusal> {
    // headers of the images are read into memory
    let _build_slot = state.build_slots.take().await;
    let upload_path = upload.path().to_path_buf();
    let unpack_claim = Arc::clone(&claim);
    let now = Timestamp::now();
    let scene = tokio::task::spawn_blocking(move || {
        let files = upload_path.join(FILES_DIRECTORY);
        let name = unpacked_upload(&upload_path, &files, &file_names, |bytes| {
            Ok(unpack_claim.make_room_for_more_blocking(bytes)?)
        })?;
        let found = images_in(&files)?;
        let scene = StoredScene {
            id: Uuid::new_v4(),
            owner,
            name,
            uploaded_at: now,
            last_used_at: now,
            images: found.images,
            unusable: found.unusable,
        };
        scene
            .write(&upload_path)
            .map_err(|error| Refusal::server("the scene could not be stored", error))?;
        Ok::<_, Refusal>(scene)
    })
    .await
    .map_err(|error| Refusal::server("the scene could not be read", error))??;
    let not_stored = |error| Refusal::server("the scene could not be stored", error);
    tokio::fs::create_dir_all(scenes_root(&state.data_dir))
        .await
        .map_err(not_stored)?;
    upload
        .move_to(&scene_directory(&state.data_dir, scene.id))
        .await
        .map_err(not_stored)?;
    Ok(scene)
}

fn unpacked_upload(
    upload: &Path,
    files: &Path,
    names: &[String],
    on_bytes_unpacked: impl FnMut(u64) -> Result<(), AssetFailure>,
) -> Result<String, Refusal> {
    let is_zip = |name: &String| lowercase_extension(Path::new(name)) == "zip";
    match names {
        [] => Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "no file field in the upload",
        )),
        [zip] if is_zip(zip) => {
            let packed = upload.join("packed.zip");
            std::fs::rename(files.join(zip), &packed)
                .map_err(|error| Refusal::server("the zip could not be read", error))?;
            unpack_zip(&packed, files, on_bytes_unpacked).map_err(|failure| match failure {
                AssetFailure::StorageFull(reason) => {
                    Refusal::new(StatusCode::INSUFFICIENT_STORAGE, reason)
                }
                failure => Refusal::new(StatusCode::BAD_REQUEST, format!("{zip}: {failure}")),
            })?;
            std::fs::remove_file(&packed)
                .map_err(|error| Refusal::server("the zip could not be deleted", error))?;
            Ok(zip.clone())
        }
        several if several.iter().any(is_zip) => Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "send one zip alone, or the files of one scene without a zip",
        )),
        [first, ..] => {
            let pixels = |name: &&String| {
                PIXEL_EXTENSIONS.contains(&lowercase_extension(Path::new(name)).as_str())
            };
            Ok(names.iter().find(pixels).unwrap_or(first).clone())
        }
    }
}

struct FoundImages {
    images: Vec<SceneImage>,
    unusable: Vec<String>,
}

struct Candidate {
    name: String,
    format: ProductFormat,
}

fn candidates(names: &[String]) -> Vec<Candidate> {
    let described: Vec<Candidate> = names
        .iter()
        .filter_map(|name| {
            let file_name = Path::new(name).file_name()?.to_str()?.to_lowercase();
            let format = match lowercase_extension(Path::new(name)).as_str() {
                "safe" if file_name == SAFE_MANIFEST => ProductFormat::Sentinel1 {
                    polarisations: Vec::new(),
                },
                "xml" if file_name.starts_with("dim_") => ProductFormat::Dimap,
                "til" => ProductFormat::Til,
                _ => return None,
            };
            Some(Candidate {
                name: name.clone(),
                format,
            })
        })
        .collect();
    let is_tile_of_a_product = |name: &str| {
        described
            .iter()
            .filter_map(|product| Path::new(&product.name).parent())
            .any(|directory| Path::new(name).starts_with(directory))
    };
    let alone: Vec<Candidate> = names
        .iter()
        .filter(|name| {
            matches!(
                lowercase_extension(Path::new(name)).as_str(),
                "tif" | "tiff"
            ) && !is_tile_of_a_product(name)
        })
        .map(|name| Candidate {
            name: name.clone(),
            format: ProductFormat::GeoTiff,
        })
        .collect();
    described.into_iter().chain(alone).collect()
}

fn nothing_found(names: &[String]) -> String {
    let has = |extension: &str| {
        names
            .iter()
            .any(|name| lowercase_extension(Path::new(name)) == extension)
    };
    if has("ntf") || has("nitf") {
        return "The images are NITF files, which are not read: order GeoTIFF, or convert each with gdal_translate -of GTiff -co TILED=YES -co COMPRESS=DEFLATE and upload the GeoTIFF alone.".to_string();
    }
    "The upload has no scene: a Pleiades or SPOT delivery has a DIM_*.XML, a WorldView delivery a .TIL, a Sentinel-1 product a manifest.safe, and any other scene is a GeoTIFF with RPC numbers, in the file or in an .RPB or _RPC.TXT beside it. Upload the whole delivery as one zip.".to_string()
}

fn images_in(files: &Path) -> Result<FoundImages, Refusal> {
    let listed = files_below(files)
        .map_err(|error| Refusal::server("the unpacked files could not be listed", error))?;
    let refuse = |reason: String| Refusal::new(StatusCode::BAD_REQUEST, reason);
    let too_long = listed.iter().find(|file| {
        let extension = lowercase_extension(Path::new(&file.name));
        ["xml", "til", "imd", "rpb", "txt", "safe"].contains(&extension.as_str())
            && file.bytes > MOST_METADATA_BYTES
    });
    if let Some(file) = too_long {
        return Err(refuse(format!(
            "{} has {} MiB, and a file that describes a scene has at most {}",
            file.name,
            file.bytes >> 20,
            MOST_METADATA_BYTES >> 20
        )));
    }
    let names: Vec<String> = listed.into_iter().map(|file| file.name).collect();
    let candidates = candidates(&names);
    if candidates.is_empty() {
        return Err(refuse(nothing_found(&names)));
    }
    if candidates.len() > MOST_IMAGES {
        return Err(refuse(format!(
            "the upload has {} images, and {MOST_IMAGES} is the most: send fewer at once",
            candidates.len()
        )));
    }
    let mut found = FoundImages {
        images: Vec::new(),
        unusable: Vec::new(),
    };
    for candidate in &candidates {
        match described_images(files, candidate) {
            Ok(images) => found.images.extend(images),
            Err(reason) => found
                .unusable
                .push(shown_reason(files, &candidate.name, &reason)),
        }
    }
    if found.images.is_empty() {
        return Err(refuse(found.unusable.join(". ")));
    }
    Ok(found)
}

// geoplumb names files by their path on this server
fn without_server_path(files: &Path, reason: &str) -> String {
    reason.replace(&format!("{}{MAIN_SEPARATOR}", files.display()), "")
}

fn shown_reason(files: &Path, image: &str, reason: &str) -> String {
    let reason = without_server_path(files, reason);
    match reason.contains(image) {
        true => reason,
        false => format!("{image}: {reason}"),
    }
}

fn reason_of(error: geoplumb::Error) -> String {
    match error {
        geoplumb::Error::Source(reason) => reason,
        other => other.to_string(),
    }
}

fn described_images(files: &Path, candidate: &Candidate) -> Result<Vec<SceneImage>, String> {
    if candidate.format.polarisations().is_none() {
        return Ok(vec![described_image(files, candidate)?]);
    }
    let directory = Path::new(&candidate.name).with_file_name("");
    let location = ProductLocation::Directory(files.join(&directory));
    let product = Sentinel1Product::open(&location).map_err(reason_of)?;
    let whole = ProductFormat::Sentinel1 {
        polarisations: product.polarisations.clone(),
    };
    let whole = RawScene::open(&whole.product(files, &candidate.name)).map_err(reason_of)?;
    for file in whole.image().tiles() {
        image_tiles::store_in_tiles(Path::new(file.location()))?;
    }
    let one_by_one = product.polarisations.iter().map(|&one| vec![one]);
    let together = (product.polarisations.len() > 1).then(|| product.polarisations.clone());
    together
        .into_iter()
        .chain(one_by_one)
        .map(|polarisations| {
            let names: Vec<&str> = polarisations.iter().map(|one| one.name()).collect();
            let image = Candidate {
                name: directory.join(names.join("+")).display().to_string(),
                format: ProductFormat::Sentinel1 { polarisations },
            };
            let described = described_image(files, &image)?;
            Ok(SceneImage {
                cell_size: ortho::cell_size_that_fits(&described, product.pixel_metres),
                ..described
            })
        })
        .collect()
}

fn described_image(files: &Path, candidate: &Candidate) -> Result<SceneImage, String> {
    let scene =
        RawScene::open(&candidate.format.product(files, &candidate.name)).map_err(reason_of)?;
    let size = scene.image().levels()[0];
    let result_format = match candidate.format {
        ProductFormat::Sentinel1 { .. } => SampleFormat::F32,
        _ => scene.sample_format(),
    };
    let block = scene.image().largest_block();
    let (longitude, latitude) = scene.middle_longitude_latitude();
    if !(-180.0..=180.0).contains(&longitude) || !(-80.0..=84.0).contains(&latitude) {
        return Err(format!(
            "its middle is at {longitude}, {latitude}, and scenes are set onto the ground between 80 degrees south and 84 north"
        ));
    }
    let epsg = utm_epsg_at(longitude, latitude);
    let crs = Crs::from_epsg(epsg).map_err(reason_of)?;
    let footprint = scene.footprint(&crs).map_err(reason_of)?;
    let extent = footprint.extent;
    let widest = extent.width().max(extent.height());
    let most = candidate.format.widest_scene_metres();
    if !(widest > 0.0 && widest <= most) {
        return Err(format!(
            "its geometry spreads it over {:.0} km, and a scene has at most {:.0}",
            widest / 1000.0,
            most / 1000.0
        ));
    }
    let degrees = projected_envelope(&crs, &Crs::wgs84(), &extent).map_err(reason_of)?;
    Ok(SceneImage {
        name: candidate.name.clone(),
        format: candidate.format.clone(),
        columns: size.width,
        rows: size.height,
        bands: scene.image().bands(),
        is_whole_numbers: result_format.integer_range().is_some(),
        bytes_per_sample: u64::from(result_format.bytes()),
        declares_nodata: scene.declares_nodata().map_err(reason_of)?,
        colour_bands: scene.colour_bands(),
        block_columns: block.width,
        block_rows: block.height,
        has_overviews: scene.image().levels().len() > 1,
        epsg,
        extent: [extent.min_x, extent.min_y, extent.max_x, extent.max_y],
        cell_size: footprint.resolution,
        bounds_degrees: [degrees.min_x, degrees.min_y, degrees.max_x, degrees.max_y],
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_delivery_has_its_products_and_no_image_for_their_tiles() {
        let found = candidates(&names(&[
            "order/IMG_MS/DIM_PHR1B_MS.XML",
            "order/IMG_MS/RPC_PHR1B_MS.XML",
            "order/IMG_MS/IMG_PHR1B_MS_R1C1.TIF",
            "order/IMG_MS/LINEAGE/STRIP_DIM.XML",
            "order/VOL_PHR.XML",
            "wv/scene.TIL",
            "wv/scene_R1C1.TIF",
            "alone/drone.tiff",
            "order/IMG_MS_2/other.tif",
            "S1A.SAFE/manifest.safe",
            "S1A.SAFE/measurement/s1a-iw-grd-vv.tiff",
        ]));
        let found: Vec<(&str, ProductFormat)> = found
            .iter()
            .map(|candidate| (candidate.name.as_str(), candidate.format.clone()))
            .collect();
        assert_eq!(
            found,
            [
                ("order/IMG_MS/DIM_PHR1B_MS.XML", ProductFormat::Dimap),
                ("wv/scene.TIL", ProductFormat::Til),
                (
                    "S1A.SAFE/manifest.safe",
                    ProductFormat::Sentinel1 {
                        polarisations: Vec::new()
                    }
                ),
                ("alone/drone.tiff", ProductFormat::GeoTiff),
                ("order/IMG_MS_2/other.tif", ProductFormat::GeoTiff),
            ]
        );
    }

    fn refusal_of_zip(entries: &[(&str, &[u8])]) -> String {
        let directory = tempfile::tempdir().unwrap();
        let files = directory.path().join(FILES_DIRECTORY);
        std::fs::create_dir(&files).unwrap();
        let mut zip = zip::ZipWriter::new(std::fs::File::create(files.join("order.zip")).unwrap());
        for (name, content) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(content).unwrap();
        }
        zip.finish().unwrap();
        let unpacked =
            unpacked_upload(directory.path(), &files, &names(&["order.zip"]), |_| Ok(()));
        let refusal = unpacked
            .and_then(|_| images_in(&files).map(drop))
            .unwrap_err();
        assert_eq!(refusal.status, StatusCode::BAD_REQUEST);
        let server_path = directory.path().to_str().unwrap();
        assert!(!refusal.reason.contains(server_path), "{}", refusal.reason);
        refusal.reason
    }

    #[test]
    fn a_zip_without_a_usable_scene_is_refused_with_what_is_missing() {
        let til = b"numTiles = 1;\nBEGIN_GROUP = TILE_1\n\tfilename = \"/etc/hostname\";\n\tULColOffset = 0;\n\tULRowOffset = 0;\n\tLRColOffset = 8;\n\tLRRowOffset = 8;\nEND_GROUP = TILE_1\nEND;\n";
        let imd = b"numRows = 9;\nnumColumns = 9;\nEND;\n";
        let rpb = include_bytes!("../../tiletopia-cli/tests/raster_ops/level.RPB");
        let too_long = vec![b' '; MOST_METADATA_BYTES as usize + 1];
        for (entries, reason) in [
            (vec![("readme.txt", b"x".as_slice())], "a DIM_*.XML"),
            (vec![("a/scene.NTF", b"x".as_slice())], "NITF"),
            (vec![("../scene.TIL", b"x".as_slice())], "leaves the zip"),
            (vec![("DIM_a.XML", too_long.as_slice())], "at most 16"),
            (
                vec![("a/DIM_a.XML", b"<Dimap_Document/>".as_slice())],
                "DIMAP",
            ),
            (
                vec![
                    ("w/s.TIL", til.as_slice()),
                    ("w/s.IMD", imd),
                    ("w/s.RPB", rpb),
                ],
                "w/s.TIL: names /etc/hostname, outside its directory",
            ),
        ] {
            let found = refusal_of_zip(&entries);
            assert!(found.contains(reason), "{reason}: {found}");
        }
    }

    fn stored(owner: &str, last_used_at: Timestamp) -> StoredScene {
        StoredScene {
            id: Uuid::new_v4(),
            owner: owner.to_string(),
            name: "order.zip".to_string(),
            uploaded_at: last_used_at,
            last_used_at,
            images: Vec::new(),
            unusable: Vec::new(),
        }
    }

    #[test]
    fn a_scene_is_deleted_48_hours_after_its_last_use() {
        let directory = tempfile::tempdir().unwrap();
        let now = Timestamp::now();
        let used = |hours: i64| stored("ada", now - SignedDuration::from_hours(hours));
        let scenes = [used(47), used(49)];
        for scene in &scenes {
            let files = scene_directory(directory.path(), scene.id);
            std::fs::create_dir_all(&files).unwrap();
            scene.write(&files).unwrap();
        }
        delete_unused_scenes(directory.path(), now).unwrap();
        let left: Vec<Uuid> = stored_scenes(directory.path())
            .unwrap()
            .iter()
            .map(|scene| scene.id)
            .collect();
        assert_eq!(left, [scenes[0].id]);
        assert!(!scene_directory(directory.path(), scenes[1].id).exists());
    }
}
