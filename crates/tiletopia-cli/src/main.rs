use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tiletopia_capture::{CaptureWorkers, Ktx2AtlasSide};
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::{MeshTilingConfig, TextureCompression, tile_meshes};
use tiletopia_core::point_cloud_tiler::PointCompression;
use tiletopia_core::spatial::GeodeticPosition;
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::dxf_reader::{self, DrawingUnit};
use tiletopia_server::db::ModelPlacement;
use tiletopia_server::reality_capture::CaptureUpload;

#[derive(Parser)]
#[command(
    name = "tiletopia",
    version,
    about = "Fast open-source 3D Tiles server"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Tile a point cloud, a mesh, an AutoCAD drawing or a Gaussian splat capture into 3D Tiles
    Tile {
        /// Input: .las, .laz, .e57, .ply, .spz, .dxf, .dwg, .obj, .gltf, .glb, or a folder of .obj, .gltf and .glb
        #[arg(short, long)]
        input: PathBuf,

        /// Output directory for tileset
        #[arg(short, long)]
        output: PathBuf,

        /// Source CRS as an EPSG code, used when the file carries none
        #[arg(long)]
        crs: Option<String>,

        /// Longitude of the origin of a mesh, a drawing or a Gaussian splat capture, in degrees
        #[arg(
            long,
            requires = "latitude",
            conflicts_with = "crs",
            allow_negative_numbers = true
        )]
        longitude: Option<f64>,

        /// Latitude of the origin of a mesh, a drawing or a Gaussian splat capture, in degrees
        #[arg(
            long,
            requires = "longitude",
            conflicts_with = "crs",
            allow_negative_numbers = true
        )]
        latitude: Option<f64>,

        /// Height of that origin above the WGS84 ellipsoid, in metres
        #[arg(long, requires = "longitude", allow_negative_numbers = true)]
        height: Option<f64>,

        /// Geometry compression: none, meshopt, draco or quantization. A point cloud takes none or meshopt
        #[arg(long, default_value = "meshopt")]
        mesh_compression: String,

        /// Texture compression of a mesh or a drawing: none or ktx2
        #[arg(long, default_value = "none")]
        texture_compression: String,

        /// Unit of a drawing that names none, such as millimetres
        #[arg(long)]
        units: Option<String>,
    },

    /// Start the tile server
    Serve {
        /// Data directory containing tilesets
        #[arg(short, long, default_value = "./data")]
        data_dir: PathBuf,

        /// Listen address
        #[arg(long, default_value = "0.0.0.0")]
        host: String,

        /// Listen port
        #[arg(short, long, default_value = "3000")]
        port: u16,
    },

    #[command(hide = true)]
    RasterOp {
        data_dir: PathBuf,
        request: PathBuf,
        output: PathBuf,
    },

    /// Set a user's role (viewer/editor/admin). Works offline against the
    /// sqlite database, so the first admin can be promoted before any admin
    /// HTTP route is reachable.
    SetRole {
        /// User email or id
        user: String,

        /// New role: viewer, editor, or admin
        role: String,

        /// Data directory containing tiletopia.db
        #[arg(short, long, default_value = "./data")]
        data_dir: PathBuf,
    },

    /// Build the world elevation COG that TILETOPIA_GLOBAL_TERRAIN_COARSE_URL names
    BuildCoarseDem {
        /// ETOPO 2022 surface elevation GeoTIFF at 60 arc-seconds
        #[arg(long)]
        etopo: PathBuf,

        /// Root of the ETOPO 2022 source id tiles at 15 arc-seconds
        #[arg(
            long,
            default_value = "https://www.ngdc.noaa.gov/mgg/global/relief/ETOPO2022/data/15s/15s_surface_sid_gtif"
        )]
        etopo_source_ids_url: String,

        /// Root of the Copernicus GLO-90 COGs
        #[arg(long, default_value = "https://copernicus-dem-90m.s3.amazonaws.com")]
        glo90_url: String,

        /// Path of the COG to write
        #[arg(short, long)]
        output: PathBuf,
    },

    /// Show information about a tileset or source file
    Info {
        /// Path to tileset.json or source file
        path: PathBuf,
    },

    /// Validate a tileset.json file
    Validate {
        /// Path to tileset.json
        path: PathBuf,
    },

    /// Build for edge/embedded deployment (ARM, minimal binary)
    Edge {
        /// Target triple (e.g. aarch64-unknown-linux-musl)
        #[arg(long, default_value = "aarch64-unknown-linux-musl")]
        target: String,

        /// Strip debug symbols
        #[arg(long, default_value = "true")]
        strip: bool,

        /// Output directory
        #[arg(short, long, default_value = "./dist")]
        output: PathBuf,
    },
}

fn model_files_under(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !path.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut entries = std::fs::read_dir(path)?
        .map(|entry| Ok(entry?.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    let mut model_files = Vec::new();
    for entry in entries {
        if entry.is_dir() || tiletopia_capture::takes(&entry) {
            model_files.extend(model_files_under(&entry)?);
        }
    }
    Ok(model_files)
}

fn edge_build_commands(target: &str, strip: bool, output: &Path) -> Vec<String> {
    let built_binary = format!("target/{target}/release/tiletopia");
    let mut commands = vec![
        format!("rustup target add {target}"),
        format!("cargo build --release --target {target} --no-default-features"),
    ];
    if strip {
        commands.push(format!("strip {built_binary}"));
    }
    commands.push(format!("cp {built_binary} {}/tiletopia", output.display()));
    commands
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rmcp=warn".into()),
        )
        .init();

    let cli = Cli::parse();
    tiletopia_server::global_terrain::search_proj_data_for_grids();

    match cli.command {
        Commands::Tile {
            input,
            output,
            crs,
            longitude,
            latitude,
            height,
            mesh_compression,
            texture_compression,
            units,
        } => {
            tracing::info!("Tiling {} → {}", input.display(), output.display());

            let mesh_compression: MeshCompression =
                serde_json::from_value(serde_json::json!(mesh_compression))?;
            let texture_compression: TextureCompression =
                serde_json::from_value(serde_json::json!(texture_compression))?;
            let extension = input
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let is_drawing = !input.is_dir() && dxf_reader::is_drawing(&extension);
            if units.is_some() && !is_drawing {
                anyhow::bail!(
                    "{} is no drawing: --units applies to those",
                    input.display()
                );
            }

            if input.is_dir() || tiletopia_capture::takes(&input) {
                let model_files = model_files_under(&input)?;
                if model_files.is_empty() {
                    anyhow::bail!("{} has no .obj, .gltf or .glb", input.display());
                }
                let upload_dir = if input.is_dir() {
                    input.as_path()
                } else {
                    input.parent().unwrap_or(Path::new("."))
                };
                std::fs::create_dir_all(&output)?;
                let stats = tiletopia_server::reality_capture::tile_folder(
                    &CaptureUpload {
                        upload_dir,
                        model_files: &model_files,
                        obj_up_axis: tiletopia_capture::UpAxis::Z,
                        placement: &ModelPlacement {
                            longitude,
                            latitude,
                            ellipsoid_height: height,
                            crs,
                            ..ModelPlacement::default()
                        },
                        workers: CaptureWorkers {
                            count: std::thread::available_parallelism()?.get(),
                            ktx2_atlas_side: Ktx2AtlasSide::Texels2048,
                        },
                    },
                    mesh_compression,
                    texture_compression,
                    &output,
                )
                .map_err(anyhow::Error::msg)?;
                tracing::info!("Done! {} tiles", stats.tile_count);
                return Ok(());
            }

            let position = longitude
                .zip(latitude)
                .map(|(longitude_degrees, latitude_degrees)| GeodeticPosition {
                    longitude_degrees,
                    latitude_degrees,
                    ellipsoid_height: height.unwrap_or(0.0),
                });
            if is_drawing {
                let Some(position) = position else {
                    anyhow::bail!(
                        "{} is a drawing, which names no place on the earth: pass --longitude and \
                         --latitude",
                        input.display()
                    );
                };
                let unit = units.as_deref().map(DrawingUnit::named).transpose()?;
                let meshes: Vec<_> = dxf_reader::read(&input, u64::MAX, unit)?
                    .into_iter()
                    .map(Into::into)
                    .collect();
                let config = MeshTilingConfig {
                    root_transform: Some(position.east_north_up_to_ecef()),
                    content_y_up: true,
                    mesh_compression,
                    texture_compression,
                    ..Default::default()
                };
                let stats = tile_meshes(&meshes, &output, &config)?;
                tracing::info!("Done! {} tiles", stats.tile_count);
                return Ok(());
            }
            if tiletopia_ingest::splat_reader::is_splat_capture(&input)? {
                if position.is_none()
                    && !tiletopia_ingest::splat_reader::may_have_georeference(&input)?
                {
                    anyhow::bail!(
                        "{} is a Gaussian splat capture, which names no place on the earth: \
                         pass --longitude and --latitude",
                        input.display()
                    );
                }
                let tiles = tiletopia_ingest::splat_reader::tile(
                    &input,
                    position.as_ref(),
                    u64::MAX,
                    &output,
                    &TilingProgress::unreported(),
                )?;
                tracing::info!("Done! {tiles} tiles");
                return Ok(());
            }
            if position.is_some() {
                anyhow::bail!(
                    "{} is a point cloud: --longitude and --latitude place meshes, drawings and Gaussian \
                     splats, and --crs places a point cloud",
                    input.display()
                );
            }

            // Read source data
            let fallback_source_epsg = crs
                .map(|crs| {
                    tiletopia_ingest::crs_detect::parse_epsg_code(&crs)
                        .ok_or_else(|| anyhow::anyhow!("--crs {crs}: not an EPSG code"))
                })
                .transpose()?;
            let scan =
                tiletopia_ingest::read_located_point_cloud(&input, fallback_source_epsg, u64::MAX)?;
            tracing::info!("Read {} points", scan.cloud.points().len());
            for point in &scan.source_points {
                if let Some(reason) = point.missing_geoid()? {
                    tracing::warn!("heights are taken as heights above the ellipsoid: {reason}");
                }
            }
            let tiles = tiletopia_core::point_cloud_tiler::tile_point_cloud(
                scan,
                &output,
                PointCompression::try_from(mesh_compression).map_err(anyhow::Error::msg)?,
                &TilingProgress::unreported(),
            )?;
            tracing::info!("Done! {tiles} tiles");
        }

        Commands::Serve {
            data_dir,
            host,
            port,
        } => {
            // checked before anything else: serving with no JWT secret would
            // leave every endpoint open, so refuse to start instead
            tiletopia_server::auth::startup_check().map_err(anyhow::Error::msg)?;
            let sign_in =
                tiletopia_server::sign_in::SignIn::from_env().map_err(anyhow::Error::msg)?;
            let ion_base_url = tiletopia_server::ion_compat::ion_base_url_from_env()
                .map_err(anyhow::Error::msg)?;

            #[cfg(feature = "martin")]
            let martin_backend = {
                use tiletopia_server::map_tiles::martin_backend;
                let backend = martin_backend::MartinTileBackend::new();
                martin_backend::register_pmtiles_dir(&backend)
                    .await
                    .map_err(anyhow::Error::msg)?;
                backend
            };

            std::fs::create_dir_all(&data_dir)?;

            let db_url = format!(
                "sqlite://{}?mode=rwc",
                data_dir.join("tiletopia.db").display()
            );
            let db = Arc::new(
                tiletopia_server::db::Database::new(&db_url)
                    .await
                    .expect("failed to open database"),
            );
            db.migrate().await.expect("failed to run migrations");
            let stranded_uploads = db
                .fail_stranded_uploads()
                .await
                .expect("failed to fail the stranded uploads");
            if stranded_uploads > 0 {
                tracing::warn!(
                    "{stranded_uploads} assets were uploading with no job and no upload credentials, they are now in error"
                );
            }

            let external_tiler_jar = std::env::var("TILETOPIA_MAGO_JAR")
                .ok()
                .map(std::path::PathBuf::from);
            let node_odm = tiletopia_server::photogrammetry::NodeOdm::from_env()
                .map_err(anyhow::Error::msg)?;
            let ids_check =
                tiletopia_server::ids_check::sidecar_from_env().map_err(anyhow::Error::msg)?;

            tiletopia_server::building_jobs::check_model_setting().map_err(anyhow::Error::msg)?;
            tiletopia_server::navisworks::check_converter_setting().map_err(anyhow::Error::msg)?;

            let webhooks = Arc::new(tiletopia_server::webhooks::WebhookQueue::new(
                Arc::clone(&db),
                tiletopia_server::webhooks::private_hosts_from_env(),
            ));
            Arc::clone(&webhooks).start();

            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            tiletopia_server::job_schedule::return_large_buffers_when_freed();

            let build_slots = tiletopia_server::elevation::BuildSlots::default();

            let global_terrain = tiletopia_server::global_terrain::GlobalTerrain::new(
                tiletopia_server::global_terrain::GlobalTerrainSettings::from_env()
                    .map_err(anyhow::Error::msg)?,
            );

            let storage = Arc::new(tiletopia_server::user_storage::UserStorage::new(
                Arc::clone(&db),
                data_dir.clone(),
                tiletopia_server::user_storage::storage_limit_from_env()
                    .map_err(anyhow::Error::msg)?,
            ));

            let job_queue = Arc::new(tiletopia_server::job_queue::JobQueue::new(
                Arc::clone(&db),
                data_dir.clone(),
                Arc::clone(&storage),
                external_tiler_jar,
                node_odm,
                Arc::clone(&webhooks),
                build_slots.clone(),
                ids_check.clone(),
                tiletopia_server::job_schedule::tiling_memory_from_env()
                    .map_err(anyhow::Error::msg)?,
                global_terrain.ground(),
            ));
            let interrupted_jobs = job_queue
                .recover_interrupted_jobs()
                .await
                .expect("failed to recover the interrupted jobs");
            if interrupted_jobs.requeued + interrupted_jobs.failed > 0 {
                tracing::warn!(
                    "of the jobs that were running when the server stopped, {} are queued again and {} failed",
                    interrupted_jobs.requeued,
                    interrupted_jobs.failed
                );
            }
            let interrupted_reports =
                tiletopia_server::model_versions::recover_after_restart(&db, &data_dir)
                    .await
                    .map_err(anyhow::Error::msg)?;
            if interrupted_reports > 0 {
                tracing::warn!(
                    "{interrupted_reports} change reports were unfinished when the server stopped, they are now failed"
                );
            }
            let interrupted_ids_checks = tiletopia_server::ids_check::fail_interrupted_checks(&db)
                .await
                .map_err(anyhow::Error::msg)?;
            if interrupted_ids_checks > 0 {
                tracing::warn!(
                    "{interrupted_ids_checks} IDS checks were running when the server stopped, they are now failed"
                );
            }
            tiletopia_server::user_storage::measure_all(&db, &data_dir)
                .await
                .map_err(anyhow::Error::msg)?;
            Arc::clone(&job_queue).start().await;

            let export_engine = Arc::new(tiletopia_server::export::ExportEngine::new());

            let scheduler = Arc::new(tiletopia_server::scheduler::Scheduler::new(
                Arc::clone(&db),
                data_dir.clone(),
                Arc::clone(&job_queue),
                Arc::clone(&export_engine),
            ));
            Arc::clone(&scheduler).start();

            let audit_log = Arc::new(tiletopia_server::audit::AuditLog::new(Arc::clone(&db)));
            if Arc::clone(&audit_log).start().is_none() {
                tracing::info!(
                    "TILETOPIA_AUDIT_RETENTION_DAYS turns the sweep off, audit entries are kept forever"
                );
            }

            #[cfg(feature = "martin")]
            let current_tileset_build = tiletopia_server::tilesets::CurrentBuild::new();

            #[cfg(feature = "martin")]
            let tileset_dir = {
                use tiletopia_server::tilesets;
                let tileset_dir = tilesets::tileset_dir(&data_dir);
                std::fs::create_dir_all(&tileset_dir)?;
                tilesets::register_ready_tilesets(&db, &martin_backend, &tileset_dir)
                    .await
                    .map_err(anyhow::Error::msg)?;
                // a build that was running when the server stopped never
                // finished, and its input is still on disk, so run it again
                let requeued = db.requeue_claimed_tileset_builds().await?;
                if requeued > 0 {
                    tracing::info!("requeued {requeued} unfinished tileset builds");
                }
                Arc::new(
                    tilesets::TilesetBuilder::new(
                        Arc::clone(&db),
                        data_dir.clone(),
                        tileset_dir.clone(),
                        martin_backend.clone(),
                        current_tileset_build.clone(),
                        Arc::clone(&storage),
                    )
                    .map_err(anyhow::Error::msg)?,
                )
                .start();
                tileset_dir
            };

            let account_limits =
                tiletopia_server::users::AccountLimits::from_env().map_err(anyhow::Error::msg)?;

            let osm_buildings = tiletopia_server::osm_buildings::OsmBuildings::new(
                tiletopia_server::osm_buildings::OsmBuildingsSettings::from_env()
                    .map_err(anyhow::Error::msg)?,
                &global_terrain,
            )
            .map_err(anyhow::Error::msg)?;
            let world_imagery = tiletopia_server::world_imagery::WorldImagery::from_env()
                .map_err(anyhow::Error::msg)?;
            tiletopia_server::ion_compat::reserve_ion_ids(
                &db,
                &tiletopia_server::ion_compat::fixed_ion_ids(
                    &global_terrain,
                    &osm_buildings,
                    world_imagery.as_ref(),
                ),
            )
            .await
            .map_err(anyhow::Error::msg)?;

            let key_usage = Arc::new(tiletopia_server::key_usage::KeyUsage::default());
            Arc::clone(&key_usage).start(Arc::clone(&db));

            let state = Arc::new(tiletopia_server::AppState {
                db,
                data_dir,
                storage,
                srtm_base_url: tiletopia_terrain::dem_cache::srtm_base_url_from_env(),
                image_collections: tiletopia_server::image_periods::collections_from_env()
                    .map_err(anyhow::Error::msg)?,
                ion_base_url,
                s3_private_hosts: tiletopia_server::s3_client::private_hosts_from_env(),
                staged_upload_ledgers: Default::default(),
                job_queue,
                realtime: tiletopia_server::realtime::RealtimeState::new(),
                audit_log,
                catalog: tiletopia_server::catalog::OpenDataCatalog::new(),
                started_at: std::time::Instant::now(),
                api_key_rate_limiter: tiletopia_server::api_keys::RateLimiter::new(),
                key_usage,
                geocoder: tiletopia_server::ion_geocode::Geocoder::from_env()
                    .map_err(anyhow::Error::msg)?,
                account_limits,
                sign_in,
                webhooks,
                export_engine,
                scheduler,
                build_slots,
                render_slots: Default::default(),
                imagery_layers: tiletopia_server::imagery::ImageryLayers::new(),
                global_terrain,
                osm_buildings,
                world_imagery,
                ids_check,
                #[cfg(feature = "martin")]
                martin_backend,
                #[cfg(feature = "martin")]
                tileset_dir,
                #[cfg(feature = "martin")]
                current_tileset_build,
            });

            let api = tiletopia_server::router(state);
            let app = match std::env::var_os(tiletopia_server::dashboard_files::GUI_DIR_ENV) {
                Some(gui_dir) => tiletopia_server::dashboard_files::with_dashboard(
                    api,
                    std::path::Path::new(&gui_dir),
                )
                .map_err(anyhow::Error::msg)?,
                None => api,
            };
            let addr = format!("{}:{}", host, port);
            tracing::info!("tiletopia server listening on http://{}", addr);

            let listener = tokio::net::TcpListener::bind(&addr).await?;
            // connect info so the audit trail can record the peer address
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await?;
        }

        Commands::RasterOp {
            data_dir,
            request,
            output,
        } => {
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            tiletopia_server::job_schedule::return_large_buffers_when_freed();
            let run = tiletopia_server::raster_ops::run_request(&data_dir, &request, &output);
            // the server shows this text to the user
            if let Err(reason) = run.await {
                eprintln!("{reason}");
                std::process::exit(1);
            }
        }

        Commands::SetRole {
            user,
            role,
            data_dir,
        } => {
            use tiletopia_server::users::UserRole;

            let role: UserRole = role.parse().map_err(anyhow::Error::msg)?;

            let db_url = format!(
                "sqlite://{}?mode=rwc",
                data_dir.join("tiletopia.db").display()
            );
            let db = tiletopia_server::db::Database::new(&db_url).await?;
            db.migrate().await?;

            // accept either an email or a uuid
            let mut record = match uuid::Uuid::parse_str(&user) {
                Ok(id) => db.get_user(id).await?,
                Err(_) => db.get_user_by_email(&user).await?.map(|(u, _)| u),
            };
            let Some(u) = record.as_mut() else {
                anyhow::bail!("no user found matching '{user}'");
            };

            u.role = role;
            db.set_user_role(u.id, &u.role).await?;
            println!("set {} ({}) to role {:?}", u.email, u.id, u.role);
        }

        Commands::BuildCoarseDem {
            etopo,
            etopo_source_ids_url,
            glo90_url,
            output,
        } => {
            let sources = tiletopia_server::coarse_dem::CoarseDemSources {
                etopo,
                etopo_source_ids_url,
                glo90_url,
            };
            // reqwest's blocking client panics inside the runtime
            let report = tokio::task::spawn_blocking(move || {
                tiletopia_server::coarse_dem::build(&sources, &output)
            })
            .await?
            .map_err(anyhow::Error::msg)?;
            println!("{report}");
        }

        Commands::Info { path } => {
            if path.extension().map(|e| e == "json").unwrap_or(false) {
                let data = std::fs::read_to_string(&path)?;
                let tileset: tiletopia_core::Tileset = serde_json::from_str(&data)?;
                println!("Tileset version: {}", tileset.asset.version);
                println!(
                    "Generator: {}",
                    tileset.asset.generator.as_deref().unwrap_or("unknown")
                );
                println!("Root geometric error: {}", tileset.geometric_error);
            } else {
                let points = tiletopia_ingest::read_point_cloud(&path)?;
                println!("Points: {}", points.len());
            }
        }

        Commands::Validate { path } => {
            let data = std::fs::read_to_string(&path)?;
            let errors = tiletopia_server::tileset_validation::validate_tileset(&data);
            if errors.is_empty() {
                println!("✓ {} is valid", path.display());
            } else {
                println!("✗ {} has {} issue(s):", path.display(), errors.len());
                for err in &errors {
                    println!("  [{:?}] {}: {}", err.severity, err.check, err.message);
                }
                std::process::exit(1);
            }
        }

        Commands::Edge {
            target,
            strip,
            output,
        } => {
            println!("Building TileTopia for edge deployment");
            println!("  Target: {}", target);
            println!("  Strip: {}", strip);
            println!("  Output: {}", output.display());
            println!();
            println!("Run the following commands:");
            for command in edge_build_commands(&target, strip, &output) {
                println!("  {command}");
            }
            println!();
            println!("Supported edge targets:");
            println!("  aarch64-unknown-linux-musl   (ARM64 - Raspberry Pi, Jetson, drones)");
            println!("  armv7-unknown-linux-musleabihf (ARMv7 - older embedded)");
            println!("  x86_64-unknown-linux-musl    (x86 static binary)");

            // Create output dir
            std::fs::create_dir_all(&output)?;

            // Write edge deployment readme
            let readme = format!(
                "# TileTopia Edge Deployment\n\n\
                 Binary built for: {}\n\n\
                 ## Usage\n\n\
                 ```sh\n\
                 # Tile locally on device\n\
                 ./tiletopia tile --input scan.las --output ./tiles\n\n\
                 # Serve tiles on local network\n\
                 TILETOPIA_ION_BASE_URL=http://<device-address>:3000 ./tiletopia serve --data-dir ./tiles --port 3000\n\
                 ```\n\n\
                 ## Resource Requirements\n\n\
                 - RAM: 256MB minimum, 1GB recommended\n\
                 - Storage: depends on dataset size\n\
                 - No runtime dependencies (statically linked)\n",
                target
            );
            std::fs::write(output.join("README.md"), readme)?;
            println!("✓ Edge deployment package prepared at {}", output.display());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_commands_name_the_target_and_the_built_binary() {
        let commands = edge_build_commands("aarch64-unknown-linux-musl", true, Path::new("./dist"));

        assert_eq!(
            commands,
            [
                "rustup target add aarch64-unknown-linux-musl",
                "cargo build --release --target aarch64-unknown-linux-musl --no-default-features",
                "strip target/aarch64-unknown-linux-musl/release/tiletopia",
                "cp target/aarch64-unknown-linux-musl/release/tiletopia ./dist/tiletopia",
            ]
        );
    }

    #[test]
    fn edge_commands_without_strip_leave_it_out() {
        let commands = edge_build_commands("x86_64-unknown-linux-musl", false, Path::new("out"));

        assert!(!commands.iter().any(|command| command.starts_with("strip")));
    }
}
