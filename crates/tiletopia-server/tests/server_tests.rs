mod common;

#[cfg(test)]
mod tests {
    use crate::common::build_state;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::sync::Arc;
    use tiletopia_server::{AppState, router};
    use tower::ServiceExt;

    async fn test_state() -> Arc<AppState> {
        state_with_engines(tiletopia_server::analysis_tiles::AnalysisEngines::new()).await
    }

    async fn state_with_engines(
        analysis_engines: tiletopia_server::analysis_tiles::AnalysisEngines,
    ) -> Arc<AppState> {
        build_state(analysis_engines, None).await
    }

    async fn state_with_external_tiler(
        external_tiler_jar: Option<std::path::PathBuf>,
    ) -> Arc<AppState> {
        build_state(
            tiletopia_server::analysis_tiles::AnalysisEngines::new(),
            external_tiler_jar,
        )
        .await
    }

    #[tokio::test]
    async fn health_endpoint() {
        let app = router(test_state().await);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn list_assets_empty() {
        let state = test_state().await;
        let (token, _uid) = signup(&state, "list-empty@example.com").await;
        let (status, assets) = list_assets(&state, Some(&token), "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(assets.is_empty());
    }

    #[tokio::test]
    async fn get_asset_not_found() {
        let state = test_state().await;
        let (token, _uid) = signup(&state, "get-missing@example.com").await;
        let uri = "/api/v1/assets/00000000-0000-0000-0000-000000000000";
        assert_eq!(get(&state, uri).await.status(), StatusCode::UNAUTHORIZED);
        let (status, _) = get_with_token(&state, uri, &token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn get_tileset_not_found() {
        let app = router(test_state().await);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/assets/00000000-0000-0000-0000-000000000000/tileset.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    // -- terrain reads --
    //
    // the exemption rule itself is unit-tested in auth::tests (the middleware
    // only enforces when TILETOPIA_JWT_SECRET is set, which a test in this
    // binary cannot do without racing every other test in the process: a test
    // that needs it set gets its own binary, see
    // martin_routes_refuse_a_tokenless_request). these two cover that the
    // routes exist and answer a tokenless GET.

    #[tokio::test]
    async fn terrain_layer_json_anonymous_ok() {
        let state = test_state().await;
        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/terrain/layer.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // what CesiumTerrainProvider's layer.json parser insists on
        assert_eq!(v["format"], "quantized-mesh-1.0");
        assert_eq!(v["projection"], "EPSG:4326");
        assert_eq!(v["scheme"], "tms");
        // relative, so it resolves against layer.json behind any proxy prefix
        assert_eq!(v["tiles"][0], "{z}/{x}/{y}.terrain?v={version}");
        assert_eq!(v["available"][0][0]["endX"], 1);
        assert_eq!(v["available"].as_array().unwrap().len() as u64, 16);
    }

    #[tokio::test]
    async fn terrain_root_tiles_serve_cesiums_request() {
        let state = test_state().await;

        for uri in [
            "/api/v1/terrain/0/0/0.terrain?v=1.0.0",
            "/api/v1/terrain/0/1/0.terrain?v=1.0.0",
        ] {
            let resp = router(Arc::clone(&state))
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(
                            "accept",
                            "application/vnd.quantized-mesh,application/octet-stream;q=0.9,*/*;q=0.01",
                        )
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                resp.headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some("application/vnd.quantized-mesh")
            );
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(bytes.len() > 88, "{uri} returned only a header");
        }
    }

    /// Write a flat local DEM under every one-degree cell these bounds touch,
    /// so a terrain request over them never reaches for SRTM.
    fn seed_local_dem(data_dir: &std::path::Path, bounds: [f64; 4]) {
        let dem_dir = data_dir.join("dem");
        std::fs::create_dir_all(&dem_dir).unwrap();
        let elevations: Vec<u8> = (0..16u32 * 16)
            .flat_map(|i| (i as f32).to_le_bytes())
            .collect();
        for (lat, lon) in tiletopia_terrain::global_dem::required_dem_tiles(bounds) {
            std::fs::write(dem_dir.join(format!("{lat}_{lon}.bin")), &elevations).unwrap();
        }
    }

    #[tokio::test]
    async fn terrain_rgb_tile_anonymous_ok() {
        let state = test_state().await;
        seed_local_dem(
            &state.data_dir,
            tiletopia_terrain::mercator::MercatorTileCoord {
                zoom: 9,
                x: 266,
                y: 186,
            }
            .bounds(),
        );

        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/terrain/rgb/9/266/186.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("image/png")
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
    }

    #[tokio::test]
    async fn terrain_rgb_rejects_malformed_coords() {
        let state = test_state().await;

        for uri in [
            "/api/v1/terrain/rgb/0/1/0.png",  // only one tile at zoom 0
            "/api/v1/terrain/rgb/16/0/0.png", // past the zoom cap
            "/api/v1/terrain/rgb/9/266/abc.png",
            "/api/v1/terrain/rgb/9/266/186.jpg",
        ] {
            let resp = router(Arc::clone(&state))
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    /// The tile every terrain test renders, narrow enough that a missing local
    /// DEM sends the handler to SRTM.
    const TERRAIN_TILE: tiletopia_terrain::global_dem::TerrainTileCoord =
        tiletopia_terrain::global_dem::TerrainTileCoord {
            zoom: 12,
            x: 2200,
            y: 1400,
        };

    #[tokio::test]
    async fn terrain_tile_anonymous_ok() {
        let state = test_state().await;

        // seed a local DEM so the handler never reaches for SRTM over the network
        seed_local_dem(&state.data_dir, TERRAIN_TILE.bounds());

        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/terrain/12/2200/1400")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/vnd.quantized-mesh")
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.len() > 88, "quantized mesh header plus vertex data");
    }

    #[tokio::test]
    async fn terrain_tile_refuses_when_srtm_fetch_fails() {
        // no local DEM here, so the handler goes upstream, and upstream is broken
        let mut state = test_state().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let failing =
                axum::Router::new().fallback(|| async { StatusCode::INTERNAL_SERVER_ERROR });
            axum::serve(listener, failing).await.unwrap();
        });
        Arc::get_mut(&mut state).unwrap().srtm_base_url = format!("http://{addr}");

        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/terrain/12/2200/1400")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // a flat 200 here is the bug: terrain looks enabled and perfectly level
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        let bounds = TERRAIN_TILE.bounds();
        let (lat, lon) = tiletopia_terrain::dem_cache::required_srtm_tiles(
            bounds[0], bounds[1], bounds[2], bounds[3],
        )[0];
        let name = tiletopia_terrain::dem_cache::srtm_tile_name(lat, lon);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains(&name), "{body} should name the failed tile");
    }

    // -- prebuilt terrain bundles --

    /// Bytes a tiler would have written into one `.terrain` file. Only the
    /// server's own handling is under test here, so the payload just has to
    /// survive the round trip byte for byte.
    const BUNDLE_TILE_BODY: &[u8] = b"quantized-mesh payload";

    fn gzipped(data: &[u8]) -> Vec<u8> {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn write_bundle_tile(dir: &std::path::Path, z: u32, x: u32, y: u32, body: Vec<u8>) {
        let column = dir.join(z.to_string()).join(x.to_string());
        std::fs::create_dir_all(&column).unwrap();
        std::fs::write(column.join(format!("{y}.terrain")), body).unwrap();
    }

    /// Lay a bundle out the way an external tiler does: a layer.json beside a
    /// {z}/{x}/{y}.terrain tree, gzipped at 0/0/0 and plain at 0/1/0.
    fn seed_terrain_bundle(
        data_dir: &std::path::Path,
        name: &str,
        layer_json: serde_json::Value,
    ) -> std::path::PathBuf {
        let dir = data_dir.join("terrain_bundles").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("layer.json"),
            serde_json::to_vec(&layer_json).unwrap(),
        )
        .unwrap();
        write_bundle_tile(&dir, 0, 0, 0, gzipped(BUNDLE_TILE_BODY));
        write_bundle_tile(&dir, 0, 1, 0, BUNDLE_TILE_BODY.to_vec());
        write_bundle_tile(&dir, 1, 2, 1, BUNDLE_TILE_BODY.to_vec());
        write_bundle_tile(&dir, 1, 3, 1, BUNDLE_TILE_BODY.to_vec());
        dir
    }

    fn bundle_layer_json() -> serde_json::Value {
        serde_json::json!({
            "tilejson": "2.1.0",
            "name": "alps",
            "version": "1.1.0",
            "format": "quantized-mesh-1.0",
            "scheme": "tms",
            "projection": "EPSG:4326",
            "bounds": [-180.0, -90.0, 180.0, 90.0],
            "tiles": ["https://assets.example.com/{z}/{x}/{y}.terrain?v={version}"],
            "available": [
                [{ "startX": 0, "startY": 0, "endX": 1, "endY": 0 }],
                [{ "startX": 2, "startY": 1, "endX": 3, "endY": 1 }]
            ]
        })
    }

    async fn get(state: &Arc<AppState>, uri: &str) -> axum::response::Response {
        router(Arc::clone(state))
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn body_bytes(resp: axum::response::Response) -> Vec<u8> {
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn bundle_layer_json_is_served_and_repointed_at_this_server() {
        let state = test_state().await;
        seed_terrain_bundle(&state.data_dir, "alps", bundle_layer_json());

        let resp = get(&state, "/api/v1/terrain/bundles/alps/layer.json").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cache = resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_string();
        assert!(cache.contains("public"), "{cache}");

        let layer: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        // what CesiumTerrainProvider's layer.json parser insists on, passed
        // through from the bundle
        assert_eq!(layer["format"], "quantized-mesh-1.0");
        assert_eq!(layer["scheme"], "tms");
        assert_eq!(layer["projection"], "EPSG:4326");
        assert_eq!(layer["version"], "1.1.0");
        // the bundle pointed at someone else's host, which would have defeated
        // the whole point of hosting it here
        assert_eq!(layer["tiles"][0], "{z}/{x}/{y}.terrain?v={version}");
        // availability the bundle carries is left exactly as it was
        assert_eq!(layer["available"][0][0]["endX"], 1);
        assert_eq!(layer["available"][1][0]["startX"], 2);
        assert_eq!(layer["available"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn bundle_availability_is_read_off_the_tile_tree_when_absent() {
        let state = test_state().await;
        let mut layer_json = bundle_layer_json();
        layer_json.as_object_mut().unwrap().remove("available");
        seed_terrain_bundle(&state.data_dir, "derived", layer_json);

        let resp = get(&state, "/api/v1/terrain/bundles/derived/layer.json").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let layer: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();

        let available = layer["available"].as_array().unwrap();
        // both levels the fixture wrote, and nothing past the deepest one
        assert_eq!(available.len(), 2);
        assert_eq!(available[0][0]["startX"], 0);
        assert_eq!(available[0][0]["endX"], 1);
        assert_eq!(available[0][0]["startY"], 0);
        assert_eq!(available[0][0]["endY"], 0);
        assert_eq!(available[1][0]["startX"], 2);
        assert_eq!(available[1][0]["endX"], 3);
        assert_eq!(available[1][0]["startY"], 1);
        assert_eq!(available[1][0]["endY"], 1);
    }

    #[tokio::test]
    async fn bundle_gzipped_tile_says_so_and_arrives_intact() {
        let state = test_state().await;
        seed_terrain_bundle(&state.data_dir, "alps", bundle_layer_json());

        let resp = get(&state, "/api/v1/terrain/bundles/alps/0/0/0.terrain?v=1.1.0").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/vnd.quantized-mesh")
        );
        // without this the browser hands Cesium the gzip container as a mesh
        assert_eq!(
            resp.headers()
                .get("content-encoding")
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );

        let body = body_bytes(resp).await;
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(body.as_slice()),
            &mut decoded,
        )
        .unwrap();
        assert_eq!(decoded, BUNDLE_TILE_BODY);
    }

    #[tokio::test]
    async fn asset_tiles_arrive_brotli_encoded_when_asked_and_plain_otherwise() {
        let state = test_state().await;
        let token = bootstrap_admin(&state, "brotli-reader@example.com").await;
        let asset_id = seed_asset(&state, tiletopia_server::AssetType::Model).await;
        let tile: Vec<u8> = b"glTF".iter().copied().cycle().take(4096).collect();
        state
            .store
            .put(
                &format!("{asset_id}/tiles/root.glb"),
                axum::body::Bytes::from(tile.clone()),
            )
            .await
            .unwrap();

        let fetch = |accept_encoding: Option<&'static str>| {
            let mut request = Request::builder()
                .uri(format!("/api/v1/assets/{asset_id}/tiles/root.glb"))
                .header("authorization", format!("Bearer {token}"));
            if let Some(accept_encoding) = accept_encoding {
                request = request.header("accept-encoding", accept_encoding);
            }
            router(Arc::clone(&state)).oneshot(request.body(Body::empty()).unwrap())
        };

        let encoded = fetch(Some("gzip, deflate, br")).await.unwrap();
        assert_eq!(encoded.status(), StatusCode::OK);
        assert_eq!(encoded.headers()["content-encoding"], "br");
        let body = body_bytes(encoded).await;
        assert!(body.len() < tile.len());
        let mut decoded = Vec::new();
        brotli::BrotliDecompress(&mut body.as_slice(), &mut decoded).unwrap();
        assert_eq!(decoded, tile);

        let plain = fetch(None).await.unwrap();
        assert!(plain.headers().get("content-encoding").is_none());
        assert_eq!(body_bytes(plain).await, tile);
    }

    #[tokio::test]
    async fn bundle_plain_tile_is_not_labelled_gzip() {
        let state = test_state().await;
        seed_terrain_bundle(&state.data_dir, "alps", bundle_layer_json());

        let resp = get(&state, "/api/v1/terrain/bundles/alps/0/1/0.terrain").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get("content-encoding").is_none());
        assert_eq!(body_bytes(resp).await, BUNDLE_TILE_BODY);
    }

    #[tokio::test]
    async fn bundle_misses_are_404_not_empty_tiles() {
        let state = test_state().await;
        seed_terrain_bundle(&state.data_dir, "alps", bundle_layer_json());

        for uri in [
            "/api/v1/terrain/bundles/alps/0/0/9.terrain", // tile the bundle has no file for
            "/api/v1/terrain/bundles/alps/7/1/1.terrain", // level the bundle has no directory for
            "/api/v1/terrain/bundles/nosuch/0/0/0.terrain",
            "/api/v1/terrain/bundles/nosuch/layer.json",
        ] {
            let resp = get(&state, uri).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn bundle_names_and_coords_that_are_not_tiles_are_refused() {
        let state = test_state().await;
        seed_terrain_bundle(&state.data_dir, "alps", bundle_layer_json());

        for uri in [
            "/api/v1/terrain/bundles/%2E%2E/layer.json",
            "/api/v1/terrain/bundles/%2E%2E/0/0/0.terrain",
            "/api/v1/terrain/bundles/alps/0/0/abc.terrain",
            "/api/v1/terrain/bundles/alps/0/0/0.png",
        ] {
            let resp = get(&state, uri).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn bundle_in_another_format_is_refused_rather_than_mislabelled() {
        let state = test_state().await;
        let mut layer_json = bundle_layer_json();
        layer_json["format"] = serde_json::json!("heightmap-1.0");
        seed_terrain_bundle(&state.data_dir, "heights", layer_json);

        let resp = get(&state, "/api/v1/terrain/bundles/heights/layer.json").await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn bundle_listing_names_what_is_hosted() {
        let state = test_state().await;
        seed_terrain_bundle(&state.data_dir, "alps", bundle_layer_json());
        seed_terrain_bundle(&state.data_dir, "iceland", bundle_layer_json());
        // a directory with no layer.json is not a bundle
        std::fs::create_dir_all(state.data_dir.join("terrain_bundles/half-copied")).unwrap();

        let resp = get(&state, "/api/v1/terrain/bundles").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let names: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(names, serde_json::json!(["alps", "iceland"]));
    }

    #[tokio::test]
    async fn bundle_listing_is_empty_when_none_are_hosted() {
        let state = test_state().await;

        let resp = get(&state, "/api/v1/terrain/bundles").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let names: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(names, serde_json::json!([]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bundle_listing_that_cannot_be_read_is_an_error_not_an_empty_list() {
        use std::os::unix::fs::PermissionsExt;

        let state = test_state().await;
        seed_terrain_bundle(&state.data_dir, "alps", bundle_layer_json());
        let root = state.data_dir.join("terrain_bundles");
        let readable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();

        // root reads a directory whatever its mode says, so there is no
        // unreadable directory to answer for
        if std::fs::read_dir(&root).is_ok() {
            std::fs::set_permissions(&root, readable).unwrap();
            return;
        }

        let resp = get(&state, "/api/v1/terrain/bundles").await;
        std::fs::set_permissions(&root, readable).unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn bundles_do_not_shadow_the_on_demand_terrain_routes() {
        let state = test_state().await;
        seed_local_dem(&state.data_dir, TERRAIN_TILE.bounds());

        let resp = get(&state, "/api/v1/terrain/12/2200/1400").await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // signs up a user and returns (bearer_token, user_id).
    async fn signup(state: &Arc<AppState>, email: &str) -> (String, String) {
        let body =
            serde_json::json!({ "email": email, "password": "pw123456", "name": "Test User" })
                .to_string();
        let resp = router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/signup")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (
            v["token"].as_str().unwrap().to_string(),
            v["user"]["id"].as_str().unwrap().to_string(),
        )
    }

    async fn create_portal_item(
        state: &Arc<AppState>,
        token: &str,
        title: &str,
        sharing: &str,
    ) -> serde_json::Value {
        let body = serde_json::json!({
            "title": title,
            "type": "map",
            "description": "a test item",
            "tags": ["alpha", "beta"],
            "sharing": sharing,
        })
        .to_string();
        let resp = router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/portal/items")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn list_portal_items(state: &Arc<AppState>, token: &str) -> Vec<serde_json::Value> {
        let resp = router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/portal/items")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn portal_requires_auth() {
        let state = test_state().await;
        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/portal/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn portal_crud_roundtrip() {
        let state = test_state().await;
        let (token, _uid) = signup(&state, "owner@example.com").await;

        let created = create_portal_item(&state, &token, "My Map", "private").await;
        assert_eq!(created["title"], "My Map");
        assert_eq!(created["type"], "map");
        assert_eq!(created["owner"], "Test User");
        assert!(created.get("owner_id").is_none(), "owner_id must not leak");
        let id = created["id"].as_str().unwrap();

        let items = list_portal_items(&state, &token).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], id);

        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/portal/items/{id}"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let items = list_portal_items(&state, &token).await;
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn portal_non_owner_cannot_delete() {
        let state = test_state().await;
        let (owner_token, _) = signup(&state, "owner2@example.com").await;
        let (other_token, _) = signup(&state, "other2@example.com").await;

        let created = create_portal_item(&state, &owner_token, "Owned", "public").await;
        let id = created["id"].as_str().unwrap();

        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/portal/items/{id}"))
                    .header("authorization", format!("Bearer {other_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // item survives the rejected delete
        let items = list_portal_items(&state, &owner_token).await;
        assert_eq!(items.len(), 1);
    }

    #[tokio::test]
    async fn portal_private_hidden_from_others() {
        let state = test_state().await;
        let (owner_token, _) = signup(&state, "owner3@example.com").await;
        let (other_token, _) = signup(&state, "other3@example.com").await;

        create_portal_item(&state, &owner_token, "Secret", "private").await;
        let shared = create_portal_item(&state, &owner_token, "Shared", "public").await;

        // owner sees both
        let owner_items = list_portal_items(&state, &owner_token).await;
        assert_eq!(owner_items.len(), 2);

        // other user sees only the public one
        let other_items = list_portal_items(&state, &other_token).await;
        assert_eq!(other_items.len(), 1);
        assert_eq!(other_items[0]["id"], shared["id"]);
    }

    async fn join_org(state: &Arc<AppState>, user_id: &str, org_id: uuid::Uuid) {
        let mut user = state
            .db
            .get_user(user_id.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        user.org_id = Some(org_id);
        state.db.update_user(&user).await.unwrap();
    }

    #[tokio::test]
    async fn portal_org_items_reach_only_the_owners_organization() {
        let state = test_state().await;
        let (owner, owner_id) = signup(&state, "owner4@example.com").await;
        let (colleague, colleague_id) = signup(&state, "colleague4@example.com").await;
        let (outsider, outsider_id) = signup(&state, "outsider4@example.com").await;
        let (no_org, _) = signup(&state, "no-org4@example.com").await;
        let org = uuid::Uuid::new_v4();
        join_org(&state, &owner_id, org).await;
        join_org(&state, &colleague_id, org).await;
        join_org(&state, &outsider_id, uuid::Uuid::new_v4()).await;

        create_portal_item(&state, &owner, "Team map", "org").await;

        assert_eq!(list_portal_items(&state, &owner).await.len(), 1);
        assert_eq!(list_portal_items(&state, &colleague).await.len(), 1);
        assert!(list_portal_items(&state, &outsider).await.is_empty());
        assert!(list_portal_items(&state, &no_org).await.is_empty());
    }

    #[tokio::test]
    async fn portal_org_items_of_an_owner_in_no_organization_reach_nobody_else() {
        let state = test_state().await;
        let (owner, _) = signup(&state, "owner5@example.com").await;
        let (other, _) = signup(&state, "other5@example.com").await;

        create_portal_item(&state, &owner, "Team map", "org").await;

        assert_eq!(list_portal_items(&state, &owner).await.len(), 1);
        assert!(list_portal_items(&state, &other).await.is_empty());
    }

    #[tokio::test]
    async fn tile_path_traversal_blocked() {
        let app = router(test_state().await);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/assets/00000000-0000-0000-0000-000000000000/tiles/../../etc/passwd")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Axum normalizes paths, so ".." gets handled at the routing level
        // Either BAD_REQUEST (our check) or NOT_FOUND (Axum path normalization) is acceptable
        assert!(
            response.status() == StatusCode::BAD_REQUEST
                || response.status() == StatusCode::NOT_FOUND
        );
    }

    async fn post_json(
        uri: &str,
        body: serde_json::Value,
    ) -> (StatusCode, Option<String>, Vec<u8>) {
        post_json_with(&test_state().await, uri, body).await
    }

    async fn post_json_with(
        state: &Arc<AppState>,
        uri: &str,
        body: serde_json::Value,
    ) -> (StatusCode, Option<String>, Vec<u8>) {
        let app = router(Arc::clone(state));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, ct, bytes)
    }

    // -- elevation --

    async fn get_body(uri: &str) -> (StatusCode, Vec<u8>) {
        let resp = router(test_state().await)
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, bytes)
    }

    #[tokio::test]
    async fn elevation_point_reads_the_staged_dem() {
        let (status, bytes) = get_body("/api/v1/elevation/point?lat=43.73&lon=7.42").await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["source"], "LocalDem");
        let elevation = v["elevation_m"].as_f64().unwrap();
        let staged = crate::common::fixture_elevation_m(43.73, 7.42);
        assert!(
            (elevation - staged).abs() < 10.0,
            "answered {elevation} where the staged tile holds {staged}"
        );
        // one degree over 121 samples is a sample every ~900 m
        assert!(v["resolution_m"].as_f64().unwrap() > 100.0);
    }

    #[tokio::test]
    async fn elevation_point_off_the_staged_dem_says_so() {
        let (status, bytes) = get_body("/api/v1/elevation/point?lat=10.0&lon=10.0").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let message = String::from_utf8_lossy(&bytes);
        assert!(message.contains("no elevation data staged"), "{message}");
    }

    #[tokio::test]
    async fn elevation_point_checks_its_coordinates() {
        for uri in [
            "/api/v1/elevation/point?lat=91&lon=7.42",
            "/api/v1/elevation/point?lat=43.73&lon=181",
            "/api/v1/elevation/point?lat=43.73",
            "/api/v1/elevation/point",
        ] {
            let (status, _) = get_body(uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn elevation_profile_walks_the_path_it_is_given() {
        // due north, the one direction the staged tile only climbs
        let (status, bytes) =
            get_body("/api/v1/elevation/profile?path=7.42,43.72;7.42,43.74;7.42,43.76").await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let points = v["points"].as_array().unwrap();
        assert_eq!(points.len(), 3);
        assert_eq!(points[0]["source"], "LocalDem");
        // the path runs north, and the staged ground climbs that way
        assert!(v["elevation_gain_m"].as_f64().unwrap() > 0.0);
        assert_eq!(v["elevation_loss_m"].as_f64().unwrap(), 0.0);
        assert!(v["total_distance_m"].as_f64().unwrap() > 2000.0);
        assert!(v["min_elevation_m"].as_f64().unwrap() < v["max_elevation_m"].as_f64().unwrap());
    }

    #[tokio::test]
    async fn elevation_profile_refuses_a_path_it_cannot_walk() {
        // off the staged tile
        let (status, bytes) = get_body("/api/v1/elevation/profile?path=7.41,43.73;10.0,10.0").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(
            String::from_utf8_lossy(&bytes).contains("no elevation data staged"),
            "{}",
            String::from_utf8_lossy(&bytes)
        );

        for uri in [
            "/api/v1/elevation/profile?path=7.41,43.73",
            "/api/v1/elevation/profile?path=7.41,43.73;north,west",
            "/api/v1/elevation/profile?path=7.41,43.73;7.42",
            "/api/v1/elevation/profile",
        ] {
            let (status, _) = get_body(uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    // -- analysis --

    /// One square per visible cell, so the shape of what is seen survives.
    #[tokio::test]
    async fn analysis_viewshed_returns_the_visible_cells() {
        let (status, ct, bytes) = post_json(
            "/api/v1/analysis/viewshed",
            serde_json::json!({ "observer": [7.42, 43.73], "height_m": 2.0, "radius_m": 1000.0 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(ct.unwrap().contains("json"));
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["type"], "FeatureCollection");
        let feature = &v["features"][0];
        assert_eq!(feature["geometry"]["type"], "MultiPolygon");
        let cells = feature["properties"]["visible_cells"].as_u64().unwrap();
        assert!(cells > 0);
        assert_eq!(
            feature["geometry"]["coordinates"].as_array().unwrap().len() as u64,
            cells
        );
        assert!(feature["properties"]["visible_area_m2"].as_f64().unwrap() > 0.0);
    }

    /// Ground the staged DEM does not reach is refused, not answered from a
    /// model of what the terrain might look like.
    #[tokio::test]
    async fn analysis_over_unstaged_ground_is_refused() {
        let (status, _, bytes) = post_json(
            "/api/v1/analysis/terrain",
            serde_json::json!({ "op": "slope", "bbox": [10.0, 10.0, 10.05, 10.05] }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let message = String::from_utf8_lossy(&bytes);
        assert!(message.contains("no elevation data staged"), "{message}");
    }

    #[tokio::test]
    async fn analysis_flood_grows_with_level() {
        // the staged tile runs from ~320 m to ~515 m across this box
        let bbox = [7.40, 43.72, 7.45, 43.75];
        let count_at = |level: f64| async move {
            let (status, _, bytes) = post_json(
                "/api/v1/analysis/flood",
                serde_json::json!({ "level_m": level, "bbox": bbox, "resolution": 48 }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            v["features"][0]["properties"]["flooded_cells"]
                .as_u64()
                .unwrap_or(0)
        };
        let low = count_at(350.0).await;
        let high = count_at(450.0).await;
        assert!(low > 0, "some ground sits below 350 m");
        assert!(high > low, "high {high} should exceed low {low}");
    }

    #[tokio::test]
    async fn analysis_terrain_serves_the_hydrology_ops() {
        for op in [
            "flow_direction",
            "flow_accumulation",
            "watershed",
            "stream_order",
        ] {
            let (status, ct, bytes) = post_json(
                "/api/v1/analysis/terrain",
                serde_json::json!({ "op": op, "bbox": [7.40, 43.72, 7.45, 43.75], "resolution": 48 }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{op}");
            assert_eq!(ct.unwrap(), "image/png", "{op}");
            let img = image::load_from_memory(&bytes).expect("valid png");
            assert_eq!((img.width(), img.height()), (48, 48), "{op}");
            if op == "watershed" {
                assert!(
                    img.to_rgba8().pixels().all(|p| p.0[3] == 255),
                    "watershed left a cell of the fixture box, which drains through one south edge cell, without a basin"
                );
            } else {
                assert!(distinct_pixels(&img) > 1, "{op} painted one flat colour");
            }
        }

        let state = test_state().await;
        let ridge_lon = (PLANE_BBOX[0] + PLANE_BBOX[2]) / 2.0;
        let ridge_to_valley_floor = (PLANE_BBOX[2] - PLANE_BBOX[0]) / 4.0;
        stage_dem_tile(&state, PLANE_TILE, 121, |lat, lon| {
            let from_valley_floor = ((lon - ridge_lon).abs() - ridge_to_valley_floor).abs();
            (1000.0 * (lat - PLANE_TILE.0 as f64) + 2000.0 * from_valley_floor) as f32
        });
        let img = plane_png(&state, "watershed", serde_json::json!({})).await;
        let mut basins: Vec<[u8; 4]> = img.pixels().map(|p| p.0).filter(|p| p[3] > 0).collect();
        basins.sort_unstable();
        basins.dedup();
        assert!(
            basins.len() >= 2,
            "two valleys either side of a ridge to the south edge painted {} basin colours",
            basins.len()
        );
    }

    const BOWL_SIDE: usize = 9;

    fn bowl_elevation(row: usize, col: usize) -> f32 {
        let last = BOWL_SIDE - 1;
        let middle = BOWL_SIDE / 2;
        if (row, col) == (last, middle) {
            return 50.0;
        }
        if row == 0 || col == 0 || row == last || col == last {
            return 100.0;
        }
        let ring = row.abs_diff(middle).max(col.abs_diff(middle));
        10.0 + 5.0 * ring as f32
    }

    #[tokio::test]
    async fn analysis_flow_accumulation_crosses_a_filled_bowl_to_its_outlet() {
        let state = test_state().await;
        let mut staged = Vec::with_capacity(BOWL_SIDE * BOWL_SIDE * 4);
        // staged dem tiles hold their rows south first
        for row in (0..BOWL_SIDE).rev() {
            for col in 0..BOWL_SIDE {
                staged.extend_from_slice(&bowl_elevation(row, col).to_le_bytes());
            }
        }
        std::fs::write(state.data_dir.join("dem/46_7.bin"), staged).unwrap();

        let resp = router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/analysis/terrain")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "op": "flow_accumulation",
                            "bbox": [7.0, 46.0, 8.0, 47.0],
                            "resolution": BOWL_SIDE,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let img = image::load_from_memory(&bytes)
            .expect("valid png")
            .to_rgba8();

        let red = |cells: f64| tiletopia_server::analysis::accumulation_color(cells)[0];
        let (bbox_red, region_red) = (red(117.0), red(140.0));
        let outlet_red = img.get_pixel(BOWL_SIDE as u32 / 2, BOWL_SIDE as u32 - 1).0[0];
        assert!(
            (bbox_red..=region_red).contains(&outlet_red),
            "outlet red {outlet_red}, expected from {bbox_red} for the bbox's 117 utm cells \
             to {region_red} for the region's 140, since the filled bowl drains through the outlet"
        );
    }

    #[tokio::test]
    async fn analysis_terrain_rejects_an_unknown_op() {
        let (status, _, bytes) = post_json(
            "/api/v1/analysis/terrain",
            serde_json::json!({ "op": "wetness", "bbox": [7.40, 43.72, 7.45, 43.75] }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = String::from_utf8_lossy(&bytes);
        assert!(message.contains("flow_accumulation"), "{message}");
    }

    fn stage_dem_tile(
        state: &AppState,
        (lat, lon): (i32, i32),
        samples: usize,
        elevation: impl Fn(f64, f64) -> f32,
    ) {
        let last = (samples - 1) as f64;
        let mut staged = Vec::with_capacity(samples * samples * 4);
        // staged dem tiles hold their rows south first, with samples on both edges of the degree
        for row in 0..samples {
            for col in 0..samples {
                let sample = elevation(
                    lat as f64 + row as f64 / last,
                    lon as f64 + col as f64 / last,
                );
                staged.extend_from_slice(&sample.to_le_bytes());
            }
        }
        std::fs::write(state.data_dir.join(format!("dem/{lat}_{lon}.bin")), staged).unwrap();
    }

    // utm zone 32's central meridian is 9 degrees east, where its grid runs true north
    const PLANE_TILE: (i32, i32) = (46, 9);
    // 0.14 degrees of latitude is about 0.2 degrees of longitude on the ground at 46.5 degrees north
    const PLANE_BBOX: [f64; 4] = [9.0, 46.43, 9.2, 46.57];
    const PLANE_SIDE: u32 = 32;

    async fn state_with_a_plane_falling_south() -> Arc<AppState> {
        let state = test_state().await;
        stage_dem_tile(&state, PLANE_TILE, 121, |lat, _| {
            1000.0 * (lat - PLANE_TILE.0 as f64) as f32
        });
        state
    }

    async fn plane_png(
        state: &Arc<AppState>,
        op: &str,
        params: serde_json::Value,
    ) -> image::RgbaImage {
        let (status, _, bytes) = post_json_with(
            state,
            "/api/v1/analysis/terrain",
            serde_json::json!({
                "op": op,
                "bbox": PLANE_BBOX,
                "resolution": PLANE_SIDE,
                "params": params,
            }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let img = image::load_from_memory(&bytes)
            .expect("valid png")
            .to_rgba8();
        assert_eq!(img.dimensions(), (PLANE_SIDE, PLANE_SIDE));
        img
    }

    #[tokio::test]
    async fn analysis_flow_accumulation_counts_the_cells_a_plane_drains() {
        let state = state_with_a_plane_falling_south().await;
        let img = plane_png(&state, "flow_accumulation", serde_json::json!({})).await;
        let middle = PLANE_SIDE / 2;
        // the ramp's green climbs from 1 to 100 cells
        let green = |cells: f64| tiletopia_server::analysis::accumulation_color(cells)[1];
        let top = img.get_pixel(middle, 0).0[1];
        // terrano routes the south border row along the edge, as pysheds does
        let above_the_border_row = img.get_pixel(middle, PLANE_SIDE - 2).0[1];
        assert!(top < green(4.0), "top green {top}");
        // the box is as tall on the ground as it is wide
        assert!(
            (green(24.0)..=green(44.0)).contains(&above_the_border_row),
            "green above the border row {above_the_border_row}, expected {}..={}",
            green(24.0),
            green(44.0)
        );
        let column: Vec<u8> = (0..PLANE_SIDE)
            .map(|row| img.get_pixel(middle, row).0[1])
            .collect();
        assert!(
            column.windows(2).all(|pair| pair[0] <= pair[1]),
            "{column:?}"
        );
    }

    #[tokio::test]
    async fn analysis_stream_order_takes_its_threshold_as_an_area() {
        let state = state_with_a_plane_falling_south().await;
        let first_order = tiletopia_server::analysis::category_color(1.0);

        let img = plane_png(&state, "stream_order", serde_json::json!({})).await;
        let opaque: Vec<[u8; 4]> = img.pixels().map(|p| p.0).filter(|p| p[3] > 0).collect();
        assert!(!opaque.is_empty(), "the default threshold leaves streams");
        assert!(
            opaque.len() < (PLANE_SIDE * PLANE_SIDE) as usize,
            "and ground off them"
        );
        // parallel columns never merge, so every stream is first order
        assert!(opaque.iter().all(|p| *p == first_order));

        let img = plane_png(
            &state,
            "stream_order",
            serde_json::json!({ "threshold": 1e12 }),
        )
        .await;
        assert!(
            img.pixels().all(|p| p.0[3] == 0),
            "no cell drains a million square kilometres"
        );

        let (status, _, _) = post_json_with(
            &state,
            "/api/v1/analysis/terrain",
            serde_json::json!({
                "op": "stream_order",
                "bbox": PLANE_BBOX,
                "params": { "threshold": -1.0 },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn analysis_viewshed_squares_sit_around_the_observer() {
        let (observer, radius_m, side) = ([7.42_f64, 43.73], 1000.0, 64usize);
        let (status, _, bytes) = post_json(
            "/api/v1/analysis/viewshed",
            serde_json::json!({ "observer": observer, "height_m": 2.0, "radius_m": radius_m, "resolution": side }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let feature = &v["features"][0];
        let squares = feature["geometry"]["coordinates"].as_array().unwrap();
        let metres_per_lon =
            tiletopia_server::elevation::METERS_PER_DEG_LAT * observer[1].to_radians().cos();
        let cell_m = 2.0 * radius_m / side as f64;
        let mut holds_the_observer = false;
        for square in squares {
            let ring = square[0].as_array().unwrap();
            let corner = |i: usize| [ring[i][0].as_f64().unwrap(), ring[i][1].as_f64().unwrap()];
            let ([west, south], [east, north]) = (corner(0), corner(2));
            let east_m = ((west + east) / 2.0 - observer[0]) * metres_per_lon;
            let north_m = ((south + north) / 2.0 - observer[1])
                * tiletopia_server::elevation::METERS_PER_DEG_LAT;
            assert!(
                east_m.hypot(north_m) <= radius_m + cell_m * std::f64::consts::SQRT_2,
                "a visible cell {} m from the observer",
                east_m.hypot(north_m)
            );
            holds_the_observer |=
                (west..=east).contains(&observer[0]) && (south..=north).contains(&observer[1]);
        }
        assert!(
            holds_the_observer,
            "the observer sees the ground it stands on"
        );
        let cells = feature["properties"]["visible_cells"].as_f64().unwrap();
        let area = feature["properties"]["visible_area_m2"].as_f64().unwrap();
        assert!(
            (area - cells * cell_m * cell_m).abs() < 1e-6 * area,
            "{area} m2 over {cells} cells of {cell_m} m"
        );
    }

    #[tokio::test]
    async fn analysis_terrain_refuses_a_box_utm_cannot_hold() {
        let (status, _, bytes) = post_json(
            "/api/v1/analysis/terrain",
            serde_json::json!({ "op": "slope", "bbox": [0.0, 89.0, 1.0, 89.99] }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
    }

    #[tokio::test]
    async fn analysis_terrain_hillshade_png_decodes() {
        let (status, ct, bytes) = post_json(
            "/api/v1/analysis/terrain",
            serde_json::json!({ "op": "hillshade", "bbox": [7.40, 43.72, 7.45, 43.75], "resolution": 48 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ct.unwrap(), "image/png");
        let img = image::load_from_memory(&bytes).expect("valid png");
        assert_eq!(img.width(), 48);
    }

    #[tokio::test]
    async fn analysis_terrain_contours_returns_lines() {
        let (status, ct, bytes) = post_json(
            "/api/v1/analysis/terrain",
            serde_json::json!({ "op": "contours", "bbox": [7.40, 43.72, 7.45, 43.75], "resolution": 64 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(ct.unwrap().contains("json"));
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["type"], "FeatureCollection");
        let feats = v["features"].as_array().unwrap();
        assert!(!feats.is_empty());
        for feature in feats {
            assert_eq!(feature["geometry"]["type"], "LineString");
            assert!(feature["properties"]["level"].is_number(), "{feature}");
            for point in feature["geometry"]["coordinates"].as_array().unwrap() {
                let (lon, lat) = (point[0].as_f64().unwrap(), point[1].as_f64().unwrap());
                // clipped endpoints on the box edge are computed in floating point
                let inside =
                    |value: f64, low: f64, high: f64| (low - 1e-9..=high + 1e-9).contains(&value);
                assert!(
                    inside(lon, 7.40, 7.45) && inside(lat, 43.72, 43.75),
                    "({lon}, {lat}) lies outside the box"
                );
            }
        }
    }

    #[tokio::test]
    async fn analysis_solar_returns_png() {
        let (status, ct, bytes) = post_json(
            "/api/v1/analysis/solar",
            serde_json::json!({ "bbox": [7.40, 43.72, 7.45, 43.75], "date": "2026-06-21", "resolution": 48 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ct.unwrap(), "image/png");
        image::load_from_memory(&bytes).expect("valid png");
    }

    #[tokio::test]
    async fn analysis_solar_takes_slopes_from_ground_distances_at_60_north() {
        let state = test_state().await;
        // a degree of latitude at 60.5 north is 111,421 m, so this plane faces south at 29.873 degrees
        stage_dem_tile(&state, (60, 9), 121, |lat, _| {
            64_000.0 * (lat - 60.0) as f32
        });
        let (status, _, bytes) = post_json_with(
            &state,
            "/api/v1/analysis/solar",
            serde_json::json!({
                "bbox": [9.0, 60.43, 9.2, 60.57],
                "date": "2026-12-21",
                "resolution": PLANE_SIDE,
            }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let img = image::load_from_memory(&bytes)
            .expect("valid png")
            .to_rgba8();
        let [red, _, _, alpha] = img.get_pixel(PLANE_SIDE / 2, PLANE_SIDE / 2).0;
        assert_eq!(alpha, 255);
        // the sun is 83.95 degrees off the zenith, so 586.7 W/m2, which the ramp paints with red 88
        assert!(red.abs_diff(88) <= 3, "red {red}");
    }

    // -- analysis xyz tiles --

    /// A tile over the shared state, so repeat calls hit the same engine.
    async fn get_tile_bytes(state: &Arc<AppState>, uri: &str) -> (StatusCode, Vec<u8>) {
        let resp = router(Arc::clone(state))
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, bytes)
    }

    fn distinct_pixels(img: &image::DynamicImage) -> usize {
        let mut seen: Vec<[u8; 4]> = img.to_rgba8().pixels().map(|p| p.0).collect();
        seen.sort_unstable();
        seen.dedup();
        seen.len()
    }

    #[tokio::test]
    async fn analysis_xyz_hillshade_tile_is_a_256_png() {
        let state = test_state().await;
        let (status, bytes) =
            get_tile_bytes(&state, "/api/v1/analysis/xyz/hillshade/12/2132/1493.png").await;
        assert_eq!(status, StatusCode::OK);
        let img = image::load_from_memory(&bytes).expect("valid png");
        assert_eq!((img.width(), img.height()), (256, 256));
        // a flat tile would mean the pull never reached the terrain
        assert!(distinct_pixels(&img) > 8);
    }

    #[tokio::test]
    async fn analysis_xyz_slope_tile_renders() {
        let state = test_state().await;
        let (status, bytes) =
            get_tile_bytes(&state, "/api/v1/analysis/xyz/slope/12/2132/1493.png").await;
        assert_eq!(status, StatusCode::OK);
        let img = image::load_from_memory(&bytes).expect("valid png");
        assert_eq!(img.width(), 256);
        assert!(distinct_pixels(&img) > 8);
    }

    /// The second call comes off the engine's chunk cache, so it has to render
    /// the same tile, not merely another valid one.
    #[tokio::test]
    async fn analysis_xyz_repeat_tile_is_identical() {
        let state = test_state().await;
        let uri = "/api/v1/analysis/xyz/hillshade/12/2132/1493.png";
        let (first_status, first) = get_tile_bytes(&state, uri).await;
        let (second_status, second) = get_tile_bytes(&state, uri).await;
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(second_status, StatusCode::OK);
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn analysis_xyz_azimuth_changes_the_tile() {
        let state = test_state().await;
        let (_, east) = get_tile_bytes(
            &state,
            "/api/v1/analysis/xyz/hillshade/12/2132/1493.png?azimuth=90",
        )
        .await;
        let (_, west) = get_tile_bytes(
            &state,
            "/api/v1/analysis/xyz/hillshade/12/2132/1493.png?azimuth=270",
        )
        .await;
        assert!(!east.is_empty());
        assert_ne!(east, west);
    }

    #[tokio::test]
    async fn analysis_xyz_unknown_op_is_rejected() {
        let state = test_state().await;
        let (status, _) =
            get_tile_bytes(&state, "/api/v1/analysis/xyz/viewshed/12/2132/1493.png").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn analysis_xyz_out_of_range_tile_is_not_found() {
        let state = test_state().await;
        let (status, _) = get_tile_bytes(&state, "/api/v1/analysis/xyz/slope/2/9/1.png").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// A turn of azimuth is the same sun, so the second call has to come off the
    /// first one's engine rather than build a second one.
    #[tokio::test]
    async fn analysis_xyz_wrapped_azimuth_is_the_same_tile() {
        let state = test_state().await;
        let (plain_status, plain) = get_tile_bytes(
            &state,
            "/api/v1/analysis/xyz/hillshade/12/2132/1493.png?azimuth=15",
        )
        .await;
        let (wrapped_status, wrapped) = get_tile_bytes(
            &state,
            "/api/v1/analysis/xyz/hillshade/12/2132/1493.png?azimuth=375",
        )
        .await;
        assert_eq!(plain_status, StatusCode::OK);
        assert_eq!(wrapped_status, StatusCode::OK);
        assert_eq!(plain, wrapped);
    }

    #[tokio::test]
    async fn analysis_xyz_non_finite_params_are_rejected() {
        let state = test_state().await;
        for uri in [
            "/api/v1/analysis/xyz/hillshade/12/2132/1493.png?azimuth=nan",
            "/api/v1/analysis/xyz/hillshade/12/2132/1493.png?azimuth=inf",
            "/api/v1/analysis/xyz/hillshade/12/2132/1493.png?altitude=-inf",
            "/api/v1/analysis/xyz/slope/12/2132/1493.png?azimuth=NaN",
        ] {
            let (status, _) = get_tile_bytes(&state, uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    // -- analysis export --

    /// The export of the same terrain the tile tests render, verified by
    /// reading the bytes back as a COG: web mercator, whole-pixel dims
    /// anchored north-west, real values everywhere on the synthetic source.
    #[tokio::test(flavor = "multi_thread")]
    async fn analysis_export_answers_a_web_mercator_cog() {
        let state = test_state().await;
        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/analysis/export/hillshade?bbox=7.30,43.50,7.32,43.51&resolution=200")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("image/tiff")
        );
        assert_eq!(
            resp.headers()
                .get("content-disposition")
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"hillshade.tif\"")
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();

        let reader = terrano_core::CogReader::open(&bytes[..]).expect("valid cog");
        let meta = reader.meta().unwrap();
        assert_eq!(meta.geo_keys.epsg(), Some(3857));
        assert_eq!(meta.pixel_width, 200.0);
        assert_eq!(meta.pixel_height, 200.0);
        // 0.02 x 0.01 degrees at 43.5N is 2226 x 1535 mercator meters, so 200
        // m/px snaps up to 12 x 8 whole pixels
        let level0 = &reader.levels()[0];
        assert_eq!((level0.width, level0.height), (12, 8));
        assert_eq!(level0.samples, 1);
        let banded = reader.read_window_bands(0, 0, 0, 12, 8).expect("window");
        let band = banded.band(0).expect("one band");
        assert!(band.data().iter().all(|v| v.is_finite()));
        // a flat export would mean the pull never reached the terrain
        let (min, max) = band
            .data()
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                (lo.min(*v), hi.max(*v))
            });
        assert!(max > min);
    }

    async fn export_bytes(state: &Arc<AppState>, uri: &str) -> Vec<u8> {
        let (status, bytes) = get_tile_bytes(state, uri).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        bytes
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn analysis_export_measures_slopes_on_the_ground_at_60_north() {
        let state = test_state().await;
        stage_dem_tile(&state, (60, 9), 121, |lat, _| {
            64_000.0 * (lat - 60.0) as f32
        });
        // a degree of latitude is 111,319.49 m, so the plane falls south at 29.896 degrees.
        // gdaldem's grey for that slope is 1 + 254 (sin 45 cos s + cos 45 sin s cos(315 - 180))
        for (op, expected, tolerance) in [("slope", 29.896, 0.05), ("hillshade", 93.4, 1.0)] {
            let bytes = export_bytes(
                &state,
                &format!("/api/v1/analysis/export/{op}?bbox=9.4,60.45,9.6,60.55&resolution=500"),
            )
            .await;
            let cog = terrano_core::CogReader::open(&bytes[..]).expect("valid cog");
            let (cols, rows) = (cog.levels()[0].width, cog.levels()[0].height);
            let window = cog.read_window_bands(0, 0, 0, cols, rows).expect("window");
            let band = window.band(0).expect("one band");
            let middle = band.data()[rows / 2 * cols + cols / 2];
            assert!((middle - expected).abs() <= tolerance, "{op} {middle}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn analysis_export_tiles_agree_with_a_smaller_export() {
        let state = test_state().await;
        let whole_bytes = export_bytes(
            &state,
            "/api/v1/analysis/export/hillshade?bbox=7.2,43.3,7.8,43.7&resolution=100",
        )
        .await;
        let corner_bytes = export_bytes(
            &state,
            "/api/v1/analysis/export/hillshade?bbox=7.2,43.5,7.5,43.7&resolution=100",
        )
        .await;
        let whole = terrano_core::CogReader::open(&whole_bytes[..]).expect("valid cog");
        let corner = terrano_core::CogReader::open(&corner_bytes[..]).expect("valid cog");

        let levels: Vec<(usize, usize)> = whole
            .levels()
            .iter()
            .map(|level| (level.width, level.height))
            .collect();
        assert_eq!(levels, vec![(668, 614), (334, 307)]);
        let (cols, rows) = (corner.levels()[0].width, corner.levels()[0].height);
        assert_eq!((cols, rows), (334, 308));

        let whole_band = whole
            .read_window_bands(0, 0, 0, cols, rows)
            .expect("window");
        let corner_band = corner
            .read_window_bands(0, 0, 0, cols, rows)
            .expect("window");
        let (whole_values, corner_values) = (
            whole_band.band(0).expect("one band").data(),
            corner_band.band(0).expect("one band").data(),
        );
        assert!(whole_values.iter().all(|v| v.is_finite()));
        for (index, (a, b)) in whole_values.iter().zip(corner_values).enumerate() {
            assert!((a - b).abs() < 1e-6, "pixel {index}: {a} against {b}");
        }

        let overview = whole
            .read_window_bands(1, 0, 0, 334, 307)
            .expect("overview");
        let overview = overview.band(0).expect("one band").data();
        assert!(overview.iter().all(|v| v.is_finite()));
        let (min, max) = overview
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                (lo.min(*v), hi.max(*v))
            });
        assert!(max > min, "the overview holds one flat value");
    }

    #[tokio::test]
    async fn analysis_export_refuses_bad_requests() {
        let state = test_state().await;
        for (uri, needle) in [
            (
                "/api/v1/analysis/export/hillshade?bbox=-180,-85,180,85&resolution=1",
                "export cap",
            ),
            (
                "/api/v1/analysis/export/hillshade?bbox=8,46,7,47&resolution=100",
                "bbox",
            ),
            (
                "/api/v1/analysis/export/hillshade?bbox=7,45,8,46&resolution=0",
                "resolution",
            ),
            (
                "/api/v1/analysis/export/hillshade?bbox=7,45,8,46&resolution=100&azimuth=nan",
                "finite",
            ),
            (
                "/api/v1/analysis/export/contour?bbox=7,45,8,46&resolution=100",
                "unknown op",
            ),
        ] {
            let (status, bytes) = get_tile_bytes(&state, uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            let body = String::from_utf8_lossy(&bytes);
            assert!(body.contains(needle), "{uri}: {body}");
        }
    }

    /// A tile waits for a render slot, and is refused once the wait runs out.
    /// Shedding past that is what keeps an anonymous caller from pinning every
    /// core. The wait is short here, the served one is two seconds.
    #[tokio::test]
    async fn analysis_xyz_refuses_a_tile_when_renders_stay_saturated() {
        let wait = std::time::Duration::from_millis(100);
        let state = state_with_engines(
            tiletopia_server::analysis_tiles::AnalysisEngines::with_render_limits(0, wait),
        )
        .await;
        let started = std::time::Instant::now();
        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/analysis/xyz/hillshade/12/2132/1493.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers().get("retry-after").unwrap(), "1");
        // it queued for the slot rather than refusing on the spot
        assert!(started.elapsed() >= wait);
    }

    // -- role management --

    async fn login(
        state: &Arc<AppState>,
        email: &str,
        password: &str,
    ) -> (StatusCode, serde_json::Value) {
        let body = serde_json::json!({ "email": email, "password": password }).to_string();
        let resp = router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, v)
    }

    // signup a user, promote it to admin straight in the db (the CLI's offline
    // bootstrap path), then log in for a token carrying the admin role.
    async fn bootstrap_admin(state: &Arc<AppState>, email: &str) -> String {
        let (_token, uid) = signup(state, email).await;
        let id = uuid::Uuid::parse_str(&uid).unwrap();
        let mut user = state.db.get_user(id).await.unwrap().unwrap();
        user.role = tiletopia_server::users::UserRole::Admin;
        state.db.update_user(&user).await.unwrap();
        let (status, body) = login(state, email, "pw123456").await;
        assert_eq!(status, StatusCode::OK);
        body["token"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn non_admin_cannot_set_role() {
        let state = test_state().await;
        let (viewer_token, _) = signup(&state, "viewer-a@example.com").await;
        let (_t, target_id) = signup(&state, "viewer-b@example.com").await;

        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/admin/users/{target_id}/role"))
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {viewer_token}"))
                    .body(Body::from(
                        serde_json::json!({ "role": "editor" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn admin_can_set_role_and_token_carries_it() {
        let state = test_state().await;
        let admin_token = bootstrap_admin(&state, "root@example.com").await;
        let (_t, target_id) = signup(&state, "promote-me@example.com").await;

        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/admin/users/{target_id}/role"))
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {admin_token}"))
                    .body(Body::from(
                        serde_json::json!({ "role": "admin" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["role"], "admin");

        // a freshly minted token for the promoted user must carry the new role;
        // prove it by using that token on an admin-only route.
        let (status, body) = login(&state, "promote-me@example.com", "pw123456").await;
        assert_eq!(status, StatusCode::OK);
        let target_token = body["token"].as_str().unwrap().to_string();
        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/admin/users")
                    .header("authorization", format!("Bearer {target_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn update_me_cannot_change_role() {
        let state = test_state().await;
        let (token, uid) = signup(&state, "self@example.com").await;

        // try to sneak a role escalation through the self-service profile update
        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/users/me")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        serde_json::json!({ "name": "New Name", "role": "admin" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["name"], "New Name");
        assert_eq!(v["role"], "viewer");

        // and it must not have been persisted either
        let id = uuid::Uuid::parse_str(&uid).unwrap();
        let stored = state.db.get_user(id).await.unwrap().unwrap();
        assert_eq!(stored.role, tiletopia_server::users::UserRole::Viewer);
    }

    fn legacy_hash(password: &str) -> String {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        let salt = [7u8; 16];
        let mut mac = Hmac::<Sha256>::new_from_slice(&salt).unwrap();
        mac.update(password.as_bytes());
        let result = mac.finalize().into_bytes();
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        format!("{}:{}", hex(&salt), hex(&result))
    }

    #[tokio::test]
    async fn legacy_password_hash_logs_in_and_is_rehashed() {
        use tiletopia_server::users::{User, UserRole};
        let state = test_state().await;

        let email = "legacy@example.com";
        let user = User {
            id: uuid::Uuid::new_v4(),
            email: email.to_string(),
            name: "Legacy".into(),
            role: UserRole::Viewer,
            org_id: None,
            created_at: jiff::Timestamp::now(),
            last_login: None,
        };
        state
            .db
            .create_user(&user, &legacy_hash("pw123456"))
            .await
            .unwrap();

        // old-format hash still authenticates
        let (status, body) = login(&state, email, "pw123456").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["token"].as_str().is_some());

        // and it was transparently upgraded to argon2id
        let (_u, stored) = state.db.get_user_by_email(email).await.unwrap().unwrap();
        assert!(
            stored.starts_with("$argon2"),
            "hash should be argon2id, got {stored}"
        );

        // wrong password still fails after migration
        let (status, _) = login(&state, email, "wrong-password").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // -- signup and login limits --

    async fn try_signup(state: &Arc<AppState>, email: &str) -> (StatusCode, serde_json::Value) {
        let body =
            serde_json::json!({ "email": email, "password": "pw123456", "name": "Test User" })
                .to_string();
        let resp = router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/signup")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, v)
    }

    async fn insert_user_created_at(
        state: &Arc<AppState>,
        email: &str,
        created_at: jiff::Timestamp,
    ) {
        use tiletopia_server::users::{User, UserRole};
        let user = User {
            id: uuid::Uuid::new_v4(),
            email: email.to_string(),
            name: "Seeded".into(),
            role: UserRole::Viewer,
            org_id: None,
            created_at,
            last_login: None,
        };
        state
            .db
            .create_user(&user, &tiletopia_server::users::hash_password("pw123456"))
            .await
            .unwrap();
    }

    fn account_limits() -> tiletopia_server::users::AccountLimits {
        tiletopia_server::users::AccountLimits {
            max_users: None,
            signups_per_hour: None,
            signups_per_address_per_hour: None,
            login_lockout_failures: None,
            account_lockout_failures: None,
            login_lockout: jiff::SignedDuration::from_mins(15),
            trusted_proxy_hops: 0,
        }
    }

    async fn login_from(
        state: &Arc<AppState>,
        email: &str,
        password: &str,
        forwarded_for: &str,
    ) -> (StatusCode, serde_json::Value) {
        let body = serde_json::json!({ "email": email, "password": password }).to_string();
        let resp = router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header("content-type", "application/json")
                    .header("x-forwarded-for", forwarded_for)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, v)
    }

    fn per_address_limits(
        per_address: u32,
        per_account: u32,
    ) -> tiletopia_server::users::AccountLimits {
        tiletopia_server::users::AccountLimits {
            login_lockout_failures: Some(per_address),
            account_lockout_failures: Some(per_account),
            trusted_proxy_hops: 1,
            ..account_limits()
        }
    }

    #[tokio::test]
    async fn failures_from_one_address_do_not_lock_another() {
        let state = crate::common::test_state_with_account_limits(per_address_limits(3, 100)).await;
        signup(&state, "owner@example.com").await;

        for _ in 0..3 {
            let (status, _) = login_from(&state, "owner@example.com", "wrong", "203.0.113.1").await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, body) =
            login_from(&state, "owner@example.com", "pw123456", "203.0.113.1").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("from this address")
        );

        // entries left of the one the trusted proxy appended are the client's own
        let (status, _) = login_from(
            &state,
            "owner@example.com",
            "pw123456",
            "198.51.100.7, 203.0.113.1",
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

        let (status, body) =
            login_from(&state, "owner@example.com", "pw123456", "198.51.100.7").await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn the_account_ceiling_locks_every_address() {
        let state = crate::common::test_state_with_account_limits(per_address_limits(3, 4)).await;
        signup(&state, "spread@example.com").await;

        for host in 1..=4 {
            let (status, _) = login_from(
                &state,
                "spread@example.com",
                "wrong",
                &format!("203.0.113.{host}"),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, body) =
            login_from(&state, "spread@example.com", "pw123456", "198.51.100.7").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        let reason = body["error"].as_str().unwrap();
        assert!(reason.contains("after 4 failed logins"), "{reason}");
        assert!(!reason.contains("from this address"), "{reason}");
    }

    #[tokio::test]
    async fn the_right_password_inside_the_window_still_logs_in() {
        let state = crate::common::test_state_with_account_limits(per_address_limits(3, 100)).await;
        signup(&state, "typo@example.com").await;
        for _ in 0..2 {
            for _ in 0..2 {
                let (status, _) =
                    login_from(&state, "typo@example.com", "wrong", "203.0.113.1").await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
            }
            let (status, _) =
                login_from(&state, "typo@example.com", "pw123456", "203.0.113.1").await;
            assert_eq!(status, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn concurrent_logins_all_complete() {
        const LOGINS: usize = 6;
        let state = crate::common::test_state_with_account_limits(per_address_limits(3, 100)).await;
        signup(&state, "busy@example.com").await;

        let mut logins = tokio::task::JoinSet::new();
        for host in 0..LOGINS {
            let state = Arc::clone(&state);
            logins.spawn(async move {
                login_from(
                    &state,
                    "busy@example.com",
                    "pw123456",
                    &format!("203.0.113.{host}"),
                )
                .await
                .0
            });
        }
        let statuses = logins.join_all().await;
        assert_eq!(statuses, vec![StatusCode::OK; LOGINS]);
    }

    #[tokio::test]
    async fn a_login_waiting_for_a_hash_slot_does_not_hold_up_other_routes() {
        let state = crate::common::test_state_with_account_limits(per_address_limits(3, 100)).await;
        signup(&state, "queued@example.com").await;

        let held = tiletopia_server::users::PASSWORD_HASH_SLOTS
            .acquire_many(tiletopia_server::users::PASSWORD_HASHES_AT_ONCE as u32)
            .await
            .unwrap();
        let waiting = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                login_from(&state, "queued@example.com", "pw123456", "203.0.113.1")
                    .await
                    .0
            })
        };

        let health = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        assert!(!waiting.is_finished());

        drop(held);
        assert_eq!(waiting.await.unwrap(), StatusCode::OK);
    }

    #[tokio::test]
    async fn signup_is_refused_once_the_store_holds_max_users() {
        let state =
            crate::common::test_state_with_account_limits(tiletopia_server::users::AccountLimits {
                max_users: Some(2),
                ..account_limits()
            })
            .await;
        insert_user_created_at(&state, "seeded@example.com", jiff::Timestamp::now()).await;
        let (status, _) = try_signup(&state, "second@example.com").await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, body) = try_signup(&state, "third@example.com").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let reason = body["error"].as_str().unwrap();
        assert!(reason.contains("full at 2 accounts"), "{reason}");
        assert_eq!(state.db.count_users().await.unwrap(), 2);

        // the accounts already there are untouched
        let (status, _) = login(&state, "seeded@example.com", "pw123456").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn signup_rate_counts_only_the_last_hour() {
        let state =
            crate::common::test_state_with_account_limits(tiletopia_server::users::AccountLimits {
                signups_per_hour: Some(2),
                ..account_limits()
            })
            .await;
        insert_user_created_at(
            &state,
            "yesterday@example.com",
            jiff::Timestamp::now() - jiff::SignedDuration::from_hours(2),
        )
        .await;
        for email in ["rate-a@example.com", "rate-b@example.com"] {
            let (status, body) = try_signup(&state, email).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }

        let (status, body) = try_signup(&state, "rate-c@example.com").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let reason = body["error"].as_str().unwrap();
        assert!(reason.contains("2 an hour"), "{reason}");
    }

    async fn signup_from(
        state: &Arc<AppState>,
        email: &str,
        forwarded_for: &str,
    ) -> (StatusCode, serde_json::Value) {
        let body =
            serde_json::json!({ "email": email, "password": "pw123456", "name": "Test User" })
                .to_string();
        let resp = router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/signup")
                    .header("content-type", "application/json")
                    .header("x-forwarded-for", forwarded_for)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, v)
    }

    #[tokio::test]
    async fn signups_from_one_address_do_not_use_up_another_address() {
        let state =
            crate::common::test_state_with_account_limits(tiletopia_server::users::AccountLimits {
                signups_per_address_per_hour: Some(3),
                signups_per_hour: Some(30),
                trusted_proxy_hops: 1,
                ..account_limits()
            })
            .await;
        for email in [
            "flood-a@example.com",
            "flood-b@example.com",
            "flood-c@example.com",
        ] {
            let (status, body) = signup_from(&state, email, "203.0.113.1").await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }

        let (status, body) = signup_from(&state, "flood-d@example.com", "203.0.113.1").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        let reason = body["error"].as_str().unwrap();
        assert!(reason.contains("from this address"), "{reason}");
        assert!(reason.contains("3 an hour"), "{reason}");

        // entries left of the one the trusted proxy appended are the client's own
        let (status, _) =
            signup_from(&state, "flood-e@example.com", "198.51.100.7, 203.0.113.1").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

        let (status, body) = signup_from(&state, "visitor@example.com", "198.51.100.7").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn failed_logins_lock_the_account_even_for_the_right_password() {
        let state =
            crate::common::test_state_with_account_limits(tiletopia_server::users::AccountLimits {
                login_lockout_failures: Some(3),
                ..account_limits()
            })
            .await;
        let (_token, uid) = signup(&state, "locked@example.com").await;
        signup(&state, "bystander@example.com").await;

        for _ in 0..3 {
            let (status, _) = login(&state, "locked@example.com", "wrong-password").await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, body) = login(&state, "locked@example.com", "pw123456").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let reason = body["error"].as_str().unwrap();
        assert!(
            reason.contains("15 minutes after 3 failed logins"),
            "{reason}"
        );

        // another account is not affected
        let (status, _) = login(&state, "bystander@example.com", "pw123456").await;
        assert_eq!(status, StatusCode::OK);

        // the lock is a row in the store, so it outlives the process that set it
        let locked_until: Option<i64> =
            sqlx::query_scalar("SELECT locked_until FROM login_failures WHERE user_id = ?")
                .bind(&uid)
                .fetch_one(&state.db.pool)
                .await
                .unwrap();
        assert!(locked_until.unwrap() > jiff::Timestamp::now().as_second());

        sqlx::query("UPDATE login_failures SET locked_until = ? WHERE user_id = ?")
            .bind(jiff::Timestamp::now().as_second() - 1)
            .bind(&uid)
            .execute(&state.db.pool)
            .await
            .unwrap();
        let (status, _) = login(&state, "locked@example.com", "pw123456").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_successful_login_resets_the_failure_count() {
        let state =
            crate::common::test_state_with_account_limits(tiletopia_server::users::AccountLimits {
                login_lockout_failures: Some(3),
                ..account_limits()
            })
            .await;
        signup(&state, "forgetful@example.com").await;
        for _ in 0..3 {
            for _ in 0..2 {
                let (status, _) = login(&state, "forgetful@example.com", "wrong").await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
            }
            let (status, _) = login(&state, "forgetful@example.com", "pw123456").await;
            assert_eq!(status, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn a_burst_of_guesses_gets_no_more_password_checks_than_the_limit() {
        const FAILURES_TO_LOCK: u32 = 3;
        const GUESSES: usize = 12;
        let state =
            crate::common::test_state_with_account_limits(tiletopia_server::users::AccountLimits {
                login_lockout_failures: Some(FAILURES_TO_LOCK),
                ..account_limits()
            })
            .await;
        signup(&state, "burst@example.com").await;

        let mut guesses = tokio::task::JoinSet::new();
        for guess in 0..GUESSES {
            let state = Arc::clone(&state);
            guesses.spawn(async move {
                login(&state, "burst@example.com", &format!("guess-{guess}"))
                    .await
                    .0
            });
        }
        let checked = guesses
            .join_all()
            .await
            .into_iter()
            .filter(|status| *status == StatusCode::UNAUTHORIZED)
            .count();
        assert!(
            checked <= FAILURES_TO_LOCK as usize,
            "{checked} guesses were checked"
        );
    }

    // -- ion-compat auth --

    // signup a user, promote to editor in the db, then log in for a token
    // carrying the editor role.
    async fn bootstrap_editor(state: &Arc<AppState>, email: &str) -> String {
        bootstrap_editor_with_id(state, email).await.0
    }

    async fn bootstrap_editor_with_id(state: &Arc<AppState>, email: &str) -> (String, String) {
        let (_token, uid) = signup(state, email).await;
        let id = uuid::Uuid::parse_str(&uid).unwrap();
        let mut user = state.db.get_user(id).await.unwrap().unwrap();
        user.role = tiletopia_server::users::UserRole::Editor;
        state.db.update_user(&user).await.unwrap();
        let (status, body) = login(state, email, "pw123456").await;
        assert_eq!(status, StatusCode::OK);
        (body["token"].as_str().unwrap().to_string(), uid)
    }

    async fn post_ion(
        state: &Arc<AppState>,
        uri: &str,
        token: Option<&str>,
        body: serde_json::Value,
    ) -> axum::response::Response {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        router(Arc::clone(state))
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn ion_create_asset_anonymous_rejected() {
        let state = test_state().await;
        let status = post_ion(
            &state,
            "/v1/assets",
            None,
            serde_json::json!({ "name": "anon", "type": "3DTILES" }),
        )
        .await
        .status();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn ion_create_asset_viewer_forbidden() {
        let state = test_state().await;
        let (viewer_token, _) = signup(&state, "ion-viewer@example.com").await;
        let status = post_ion(
            &state,
            "/v1/assets",
            Some(&viewer_token),
            serde_json::json!({ "name": "nope", "type": "3DTILES" }),
        )
        .await
        .status();
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn ion_create_asset_editor_succeeds() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "ion-editor@example.com").await;
        let status = post_ion(
            &state,
            "/v1/assets",
            Some(&editor_token),
            serde_json::json!({
                "name": "yes",
                "type": "3DTILES",
                "options": { "sourceType": "POINT_CLOUD" },
            }),
        )
        .await
        .status();
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn ion_list_assets_anonymous_rejected() {
        let state = test_state().await;
        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/v1/assets")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // -- ion endpoint resolution --

    async fn seed_asset(
        state: &Arc<AppState>,
        asset_type: tiletopia_server::AssetType,
    ) -> uuid::Uuid {
        use tiletopia_server::{Asset, AssetStatus};

        let id = uuid::Uuid::new_v4();
        state
            .db
            .create_asset(&Asset {
                id,
                name: "seeded".into(),
                asset_type,
                status: AssetStatus::Ready,
                created_at: jiff::Timestamp::now(),
                tile_count: 0,
                size_bytes: 0,
                description: String::new(),
                tags: vec![],
                owner_id: None,
                tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
            })
            .await
            .unwrap();
        id
    }

    // tiletopia reads the role out of the token, so one admin token works against every state
    async fn ion_reader_token() -> String {
        static TOKEN: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();
        TOKEN
            .get_or_init(|| async {
                let state = test_state().await;
                bootstrap_admin(&state, "ion-reader@example.com").await
            })
            .await
            .clone()
    }

    async fn ion_endpoint(
        state: &Arc<AppState>,
        id: impl std::fmt::Display,
    ) -> (StatusCode, serde_json::Value) {
        let token = ion_reader_token().await;
        let (status, bytes) =
            get_with_token(state, &format!("/v1/assets/{id}/endpoint"), &token).await;
        let body = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, body)
    }

    fn url_path(url: &str) -> String {
        let after_scheme = url.split_once("://").unwrap().1;
        format!("/{}", after_scheme.split_once('/').unwrap().1)
    }

    #[tokio::test]
    async fn ion_endpoint_for_terrain_points_at_a_bundle_cesium_can_load() {
        let state = test_state().await;
        let id = seed_asset(&state, tiletopia_server::AssetType::Terrain).await;
        seed_terrain_bundle(&state.data_dir, &id.to_string(), bundle_layer_json());

        let (status, body) = ion_endpoint(&state, id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["type"], "TERRAIN");
        // CesiumJS maps attributions unguarded, so a missing field throws
        // before any tile is asked for
        assert_eq!(body["attributions"], serde_json::json!([]));

        let url = body["url"].as_str().unwrap();
        assert!(
            url.contains(&format!("/api/v1/terrain/bundles/{id}/?tile_key=")),
            "{url} is not a terrain directory"
        );

        // what CesiumTerrainProvider.fromUrl does with that url: fetch
        // layer.json off its path and keep its query
        let path = url_path(url);
        let (directory, query) = path.split_once('?').unwrap();
        let resp = get(&state, &format!("{directory}layer.json?{query}")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let layer: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(layer["format"], "quantized-mesh-1.0");

        // and the tile template that layer.json advertises, resolved against it
        let tile = get(&state, &format!("{directory}0/0/0.terrain?v=1.1.0&{query}")).await;
        assert_eq!(tile.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn ion_endpoint_for_terrain_without_a_bundle_says_so() {
        let state = test_state().await;
        let id = seed_asset(&state, tiletopia_server::AssetType::Terrain).await;

        let (status, body) = ion_endpoint(&state, id).await;
        // a tileset.json url here would not even fail loudly: CesiumJS reads
        // the 404 on layer.json as a legacy heightmap layer and 404s every tile
        assert_eq!(status, StatusCode::NOT_FOUND);
        let message = body["message"].as_str().unwrap();
        assert!(
            message.contains("terrain_bundles") && message.contains(&id.to_string()),
            "{message} does not name the bundle the operator has to put there"
        );
    }

    #[tokio::test]
    async fn ion_endpoint_for_a_tileset_asset_names_its_tileset() {
        let state = test_state().await;
        let id = seed_asset(&state, tiletopia_server::AssetType::PointCloud).await;

        let (status, body) = ion_endpoint(&state, id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["type"], "3DTILES");
        assert_eq!(body["attributions"], serde_json::json!([]));
        assert!(
            body["url"]
                .as_str()
                .unwrap()
                .contains(&format!("/api/v1/assets/{id}/tileset.json?tile_key=")),
            "{}",
            body["url"]
        );
    }

    #[tokio::test]
    async fn ion_endpoint_urls_start_with_the_base_url_in_the_state() {
        let mut state = test_state().await;
        Arc::get_mut(&mut state).unwrap().ion_base_url = "https://tiles.example.com".to_string();
        let id = seed_asset(&state, tiletopia_server::AssetType::PointCloud).await;

        let (status, body) = ion_endpoint(&state, id).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["url"].as_str().unwrap().starts_with(&format!(
                "https://tiles.example.com/api/v1/assets/{id}/tileset.json?tile_key="
            )),
            "{}",
            body["url"]
        );
    }

    #[tokio::test]
    async fn ion_endpoint_for_imagery_refuses_instead_of_naming_a_tileset() {
        let state = test_state().await;
        let id = seed_asset(&state, tiletopia_server::AssetType::Imagery).await;

        let (status, body) = ion_endpoint(&state, id).await;
        // a tileset.json url typed IMAGERY sends cesium's TMS provider looking
        // for tilemapresource.xml next to a 3D Tiles tileset
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert!(body["url"].is_null());
        let message = body["message"].as_str().unwrap();
        assert!(
            message.contains("imagery"),
            "{message} does not say why there is no endpoint"
        );
    }

    async fn ion_assets(state: &Arc<AppState>) -> Vec<serde_json::Value> {
        let token = ion_reader_token().await;
        let (status, bytes) = get_with_token(state, "/v1/assets", &token).await;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        body["items"].as_array().unwrap().clone()
    }

    #[tokio::test]
    async fn ion_list_id_is_what_the_id_routes_take() {
        let state = test_state().await;
        let uuid = seed_asset(&state, tiletopia_server::AssetType::PointCloud).await;

        let items = ion_assets(&state).await;
        let ion_id = items[0]["id"].as_i64().unwrap();

        // the number off the list is all an Ion client has, and
        // IonImageryProvider.fromAssetId refuses an id that is not one
        let token = ion_reader_token().await;
        let (status, bytes) = get_with_token(&state, &format!("/v1/assets/{ion_id}"), &token).await;
        assert_eq!(status, StatusCode::OK);
        let asset: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(asset["id"].as_i64().unwrap(), ion_id);

        let (status, body) = ion_endpoint(&state, ion_id).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["url"]
                .as_str()
                .unwrap()
                .contains(&format!("/api/v1/assets/{uuid}/tileset.json?tile_key=")),
            "{} is not the asset the number stands for",
            body["url"]
        );
    }

    #[tokio::test]
    async fn ion_ids_are_never_shared_or_reused() {
        let state = test_state().await;
        seed_asset(&state, tiletopia_server::AssetType::PointCloud).await;
        let second = seed_asset(&state, tiletopia_server::AssetType::PointCloud).await;

        let ids: Vec<i64> = ion_assets(&state)
            .await
            .iter()
            .map(|a| a["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);

        // deleting the newest asset must not put its number back in circulation
        state.db.delete_asset(second).await.unwrap();
        seed_asset(&state, tiletopia_server::AssetType::PointCloud).await;
        let after: Vec<i64> = ion_assets(&state)
            .await
            .iter()
            .map(|a| a["id"].as_i64().unwrap())
            .collect();
        assert_eq!(after.len(), 2);
        assert_ne!(after[0], after[1]);
        assert!(!ids.contains(&after.iter().copied().max().unwrap()));
    }

    #[tokio::test]
    async fn ion_ids_are_backfilled_for_rows_that_predate_them() {
        let state = test_state().await;
        seed_asset(&state, tiletopia_server::AssetType::PointCloud).await;
        seed_asset(&state, tiletopia_server::AssetType::PointCloud).await;

        // what a database written before ion_id existed looks like
        sqlx::query("UPDATE assets SET ion_id = NULL")
            .execute(&state.db.pool)
            .await
            .unwrap();
        state.db.migrate().await.unwrap();

        let ids: Vec<i64> = ion_assets(&state)
            .await
            .iter()
            .map(|a| a["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert!(ids.iter().all(|id| *id > 0));

        // and the routes take the numbers the backfill handed out
        let (status, _) = ion_endpoint(&state, ids[0]).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn ion_endpoint_for_a_missing_asset_is_not_a_terrain_answer() {
        let state = test_state().await;
        let (status, body) = ion_endpoint(&state, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body["url"].is_null());
    }

    // -- czml uploads --

    const CZML_DOCUMENT: &str = r#"[{"id":"document","version":"1.0"},
{"id":"pin","position":{"cartographicDegrees":[-75.0, 40.0, 0.0]}}]"#;

    #[tokio::test]
    async fn a_czml_upload_is_served_back_byte_for_byte_and_resolves_as_czml() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "czml-editor@example.com").await;

        let (status, asset) = upload_parts(
            &state,
            Some(&editor_token),
            &[(
                "file",
                Some("scene.czml"),
                CZML_DOCUMENT.as_bytes().to_vec(),
            )],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{asset}");
        assert_eq!(asset["asset_type"], "czml");
        assert_eq!(asset["status"], "ready");
        assert!(asset["job_id"].is_null());

        let id = asset["id"].as_str().unwrap();
        let (status, endpoint) = ion_endpoint(&state, id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(endpoint["type"], "CZML");
        let document_uri = url_path(endpoint["url"].as_str().unwrap());
        let key = asset["tile_key"].as_str().unwrap();
        assert_eq!(
            document_uri,
            format!("/api/v1/assets/{id}/czml?tile_key={key}")
        );

        let response = get(&state, &document_uri).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(body_bytes(response).await, CZML_DOCUMENT.as_bytes());
    }

    #[tokio::test]
    async fn a_czml_upload_that_does_not_open_with_a_document_packet_is_refused() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "bad-czml-editor@example.com").await;

        let (status, _) = upload_parts(
            &state,
            Some(&editor_token),
            &[("file", Some("scene.czml"), br#"[{"id":"pin"}]"#.to_vec())],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(asset_directories(&state).is_empty());
    }

    // -- dxf units --

    const DXF_TRIANGLE_ENTITIES: &str = "0\nSECTION\n2\nENTITIES\n0\n3DFACE\n\
        10\n0\n20\n0\n30\n0\n11\n1000\n21\n0\n31\n0\n\
        12\n0\n22\n1000\n32\n0\n13\n0\n23\n1000\n33\n0\n\
        0\nENDSEC\n0\nEOF\n";

    fn dxf_with_insunits(code: &str) -> String {
        format!(
            "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n{code}\n0\nENDSEC\n{DXF_TRIANGLE_ENTITIES}"
        )
    }

    async fn upload_dxf(
        state: &Arc<AppState>,
        token: &str,
        drawing: &str,
        units: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut parts: Vec<UploadPart<'_>> = vec![
            ("file", Some("drawing.dxf"), drawing.as_bytes().to_vec()),
            ("longitude", None, b"10".to_vec()),
            ("latitude", None, b"20".to_vec()),
        ];
        if let Some(units) = units {
            parts.push(("units", None, units.as_bytes().to_vec()));
        }
        upload_parts(state, Some(token), &parts).await
    }

    #[tokio::test]
    async fn a_unitless_dxf_upload_needs_a_units_field_and_its_job_keeps_it() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "dxf-units-editor@example.com").await;
        let unitless = dxf_with_insunits("0");

        let (status, _) = upload_dxf(&state, &token, &unitless, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(asset_directories(&state).is_empty());

        let (status, asset) = upload_dxf(&state, &token, &unitless, Some("millimetres")).await;
        assert_eq!(status, StatusCode::CREATED, "{asset}");
        let job_id = uuid::Uuid::parse_str(asset["job_id"].as_str().unwrap()).unwrap();
        let job = state.job_queue.get_status(job_id).await.unwrap().unwrap();
        assert_eq!(job.placement.units.as_deref(), Some("millimetres"));
    }

    #[tokio::test]
    async fn a_dxf_units_field_that_conflicts_or_names_no_unit_is_refused() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "dxf-conflict-editor@example.com").await;
        let millimetre_drawing = dxf_with_insunits("4");

        for units in ["inches", "furlongs"] {
            let (status, _) = upload_dxf(&state, &token, &millimetre_drawing, Some(units)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "units={units}");
        }
        let (status, asset) =
            upload_dxf(&state, &token, &millimetre_drawing, Some("millimetres")).await;
        assert_eq!(status, StatusCode::CREATED, "{asset}");

        let (status, _) = upload_parts(
            &state,
            Some(&token),
            &[
                ("file", Some("t.glb"), b"glTF-bytes".to_vec()),
                ("units", None, b"millimetres".to_vec()),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // -- native asset write auth --

    // send a bodyless native asset write and return just the status.
    async fn asset_write(
        state: &Arc<AppState>,
        method: &str,
        uri: &str,
        token: Option<&str>,
    ) -> StatusCode {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        router(Arc::clone(state))
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    // multipart upload of a tiny .glb, which detects as Model.
    async fn upload_glb(
        state: &Arc<AppState>,
        token: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        upload_named(state, token, "t.glb").await
    }

    async fn upload_named(
        state: &Arc<AppState>,
        token: Option<&str>,
        filename: &str,
    ) -> (StatusCode, serde_json::Value) {
        upload_parts(
            state,
            token,
            &[("file", Some(filename), b"glTF-bytes".to_vec())],
        )
        .await
    }

    // one multipart part: field name, the filename it carries if any, and the value.
    type UploadPart<'a> = (&'a str, Option<&'a str>, Vec<u8>);

    // POST /api/v1/assets with the parts in the order given.
    async fn upload_parts(
        state: &Arc<AppState>,
        token: Option<&str>,
        parts: &[UploadPart<'_>],
    ) -> (StatusCode, serde_json::Value) {
        let boundary = "tiletopiatestboundary";
        let mut body: Vec<u8> = Vec::new();
        for (field, filename, value) in parts {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"")
                    .as_bytes(),
            );
            if let Some(filename) = filename {
                body.extend_from_slice(format!("; filename=\"{filename}\"").as_bytes());
            }
            body.extend_from_slice(b"\r\n\r\n");
            body.extend_from_slice(value);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let mut req = Request::builder()
            .method("POST")
            .uri("/api/v1/assets")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            );
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let resp = router(Arc::clone(state))
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, v)
    }

    // the per-asset directories the uploads created, named by asset id.
    fn asset_directories(state: &Arc<AppState>) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(&state.data_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok())
            })
            .collect()
    }

    #[tokio::test]
    async fn upload_larger_than_the_default_body_limit_is_stored_whole() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "big-upload-editor@example.com").await;

        // axum's own default caps the body at 2 MB
        let file = vec![b'x'; 3 * 1024 * 1024];
        let (status, asset) = upload_parts(
            &state,
            Some(&editor_token),
            &[("file", Some("big.tif"), file.clone())],
        )
        .await;

        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(asset["size_bytes"].as_u64(), Some(file.len() as u64));
        let stored = state
            .data_dir
            .join(asset["id"].as_str().unwrap())
            .join("input")
            .join("big.tif");
        assert_eq!(std::fs::metadata(&stored).unwrap().len(), file.len() as u64);
    }

    #[tokio::test]
    async fn a_name_field_after_the_file_field_still_names_the_asset() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "late-name-editor@example.com").await;

        let (status, asset) = upload_parts(
            &state,
            Some(&editor_token),
            &[
                ("file", Some("sent.tif"), vec![b'x'; 3 * 1024 * 1024]),
                ("name", None, b"renamed.tif".to_vec()),
            ],
        )
        .await;

        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(asset["name"].as_str(), Some("renamed.tif"));
        let input_dir = state
            .data_dir
            .join(asset["id"].as_str().unwrap())
            .join("input");
        assert!(input_dir.join("renamed.tif").exists());
        assert!(!input_dir.join("sent.tif").exists());
    }

    #[tokio::test]
    async fn a_traversing_filename_writes_nothing_outside_the_asset_directory() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "traversal-file-editor@example.com").await;

        let (status, _) = upload_parts(
            &state,
            Some(&editor_token),
            &[("file", Some("../../evil.glb"), b"glTF-bytes".to_vec())],
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        // input/../.. walks out of the asset directory into the data directory
        assert!(!state.data_dir.join("evil.glb").exists());
        assert!(asset_directories(&state).is_empty());
    }

    #[tokio::test]
    async fn a_traversing_name_field_cannot_rename_out_of_the_asset_directory() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "traversal-name-editor@example.com").await;

        let (status, _) = upload_parts(
            &state,
            Some(&editor_token),
            &[
                ("file", Some("sent.glb"), b"glTF-bytes".to_vec()),
                ("name", None, b"../../evil.glb".to_vec()),
            ],
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!state.data_dir.join("evil.glb").exists());
        assert!(asset_directories(&state).is_empty());
    }

    #[tokio::test]
    async fn a_refused_extension_leaves_no_streamed_file_behind() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "bad-extension-editor@example.com").await;

        let (status, _) = upload_parts(
            &state,
            Some(&editor_token),
            &[("file", Some("notes.txt"), vec![b'x'; 3 * 1024 * 1024])],
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(asset_directories(&state).is_empty());
    }

    #[tokio::test]
    async fn native_create_asset_anonymous_rejected() {
        let state = test_state().await;
        let (status, _) = upload_glb(&state, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn native_create_asset_viewer_forbidden() {
        let state = test_state().await;
        let (viewer_token, _) = signup(&state, "native-viewer@example.com").await;
        let (status, _) = upload_glb(&state, Some(&viewer_token)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn native_create_asset_editor_succeeds() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "native-editor@example.com").await;
        let (status, asset) = upload_glb(&state, Some(&editor_token)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(asset["id"].as_str().is_some());
    }

    #[tokio::test]
    async fn upload_returns_tiling_job_id() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "upload-job-editor@example.com").await;

        let (status, asset) = upload_named(&state, Some(&editor_token), "cloud.las").await;
        assert_eq!(status, StatusCode::CREATED);
        let job_id = uuid::Uuid::parse_str(asset["job_id"].as_str().expect("job_id in response"))
            .expect("job_id is a uuid");
        let job = state.db.get_job(job_id).await.unwrap().expect("job exists");
        assert_eq!(
            job.asset_id,
            uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap()
        );

        // a model goes to the external tiler on upload the same way
        let (status, model) = upload_glb(&state, Some(&editor_token)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(model["job_id"].as_str().is_some());

        let (status, terrain) = upload_named(&state, Some(&editor_token), "dem.tif").await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(terrain["job_id"].as_str().is_some());
    }

    #[tokio::test]
    async fn asset_jobs_route_finds_the_tiling_job_without_the_upload_response() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "asset-jobs-editor@example.com").await;

        let (status, asset) = upload_named(&state, Some(&editor_token), "cloud.las").await;
        assert_eq!(status, StatusCode::CREATED);
        let uri = format!("/api/v1/assets/{}/jobs", asset["id"].as_str().unwrap());

        // the route a client that only listed the asset has to use
        let req = Request::builder()
            .method("GET")
            .uri(&uri)
            .header("authorization", format!("Bearer {editor_token}"));
        let resp = router(Arc::clone(&state))
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let jobs: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(jobs.as_array().expect("a list of jobs").len(), 1);
        assert_eq!(jobs[0]["id"], asset["job_id"]);
        assert_eq!(jobs[0]["asset_id"], asset["id"]);
    }

    #[tokio::test]
    async fn native_delete_asset_requires_editor() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "native-del-editor@example.com").await;
        let (status, asset) = upload_glb(&state, Some(&editor_token)).await;
        assert_eq!(status, StatusCode::CREATED);
        let uri = format!("/api/v1/assets/{}", asset["id"].as_str().unwrap());

        assert_eq!(
            asset_write(&state, "DELETE", &uri, None).await,
            StatusCode::UNAUTHORIZED
        );

        let (viewer_token, _) = signup(&state, "native-del-viewer@example.com").await;
        assert_eq!(
            asset_write(&state, "DELETE", &uri, Some(&viewer_token)).await,
            StatusCode::FORBIDDEN
        );

        assert_eq!(
            asset_write(&state, "DELETE", &uri, Some(&editor_token)).await,
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn native_start_tiling_requires_editor() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "native-tile-editor@example.com").await;
        let (status, asset) = upload_glb(&state, Some(&editor_token)).await;
        assert_eq!(status, StatusCode::CREATED);
        let uri = format!("/api/v1/assets/{}/tile", asset["id"].as_str().unwrap());

        assert_eq!(
            asset_write(&state, "POST", &uri, None).await,
            StatusCode::UNAUTHORIZED
        );

        let (viewer_token, _) = signup(&state, "native-tile-viewer@example.com").await;
        assert_eq!(
            asset_write(&state, "POST", &uri, Some(&viewer_token)).await,
            StatusCode::FORBIDDEN
        );

        // the editor gets past authz; the job itself may still fail on content
        let status = asset_write(&state, "POST", &uri, Some(&editor_token)).await;
        assert!(status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN);
    }

    // -- catalog dataset add auth --

    async fn catalog_add(
        state: &Arc<AppState>,
        dataset_id: &str,
        token: Option<&str>,
    ) -> axum::response::Response {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/catalog/{dataset_id}/add"))
            .header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let body = serde_json::json!({
            "name": "dem tile",
            "bounds": { "west": 0.0, "south": 0.0, "east": 1.0, "north": 1.0 },
        });
        router(Arc::clone(state))
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn catalog_add_anonymous_rejected() {
        let state = test_state().await;
        assert_eq!(
            catalog_add(&state, "copernicus-dem-30", None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(state.db.list_assets().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn catalog_add_viewer_forbidden() {
        let state = test_state().await;
        let (viewer_token, _) = signup(&state, "catalog-viewer@example.com").await;
        assert_eq!(
            catalog_add(&state, "copernicus-dem-30", Some(&viewer_token))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert!(state.db.list_assets().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn catalog_add_imagery_is_refused_and_creates_nothing() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "catalog-imagery-editor@example.com").await;
        let imagery_ids: Vec<String> = state
            .catalog
            .list(Some(&tiletopia_server::catalog::DatasetCategory::Imagery))
            .into_iter()
            .map(|dataset| dataset.id.clone())
            .collect();
        assert!(!imagery_ids.is_empty());

        for dataset_id in imagery_ids {
            let resp = catalog_add(&state, &dataset_id, Some(&editor_token)).await;
            assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED, "{dataset_id}");
            let message = String::from_utf8(body_bytes(resp).await).unwrap();
            assert!(message.contains(&dataset_id), "{message}");
        }
        assert!(state.db.list_assets().await.unwrap().is_empty());
        assert!(state.db.next_queued_job(&[]).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn catalog_add_editor_records_owner() {
        let state = test_state().await;
        let (editor_token, uid) =
            bootstrap_editor_with_id(&state, "catalog-editor@example.com").await;
        assert_eq!(
            catalog_add(&state, "copernicus-dem-30", Some(&editor_token))
                .await
                .status(),
            StatusCode::CREATED
        );

        let assets = state.db.list_assets().await.unwrap();
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].owner_id.as_deref(), Some(uid.as_str()));
    }

    #[tokio::test]
    async fn re_tiling_a_catalog_asset_is_refused_naming_the_missing_input() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "catalog-retile-editor@example.com").await;
        assert_eq!(
            catalog_add(&state, "copernicus-dem-30", Some(&editor_token))
                .await
                .status(),
            StatusCode::CREATED
        );
        let asset_id = state.db.list_assets().await.unwrap()[0].id;

        let request = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/assets/{asset_id}/tile"))
            .header("authorization", format!("Bearer {editor_token}"))
            .body(Body::empty())
            .unwrap();
        let response = router(Arc::clone(&state)).oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let message = String::from_utf8_lossy(&bytes);
        assert!(message.contains("no uploaded input"), "{message}");
        assert_eq!(
            state.db.list_jobs_for_asset(asset_id).await.unwrap().len(),
            1
        );
    }

    // -- realtime collaboration websocket --

    // serve the router on a loopback port so a real websocket handshake can run.
    async fn serve(state: &Arc<AppState>) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(Arc::clone(state));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn realtime_route_is_mounted_and_rejects_anonymous() {
        let state = test_state().await;
        let resp = router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/realtime/room-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // 401, not 404: the route exists and the join gate is what refused
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // a handshake request. into_client_request fills in the five required ws
    // headers; `subprotocol` is the raw Sec-WebSocket-Protocol offer so a test
    // can send a malformed one.
    fn ws_request(
        addr: std::net::SocketAddr,
        path: &str,
        subprotocol: Option<&str>,
        bearer: Option<&str>,
    ) -> tokio_tungstenite::tungstenite::http::Request<()> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderName};

        let mut req = format!("ws://{addr}{path}").into_client_request().unwrap();
        if let Some(p) = subprotocol {
            req.headers_mut().insert(
                HeaderName::from_static("sec-websocket-protocol"),
                p.parse().unwrap(),
            );
        }
        if let Some(t) = bearer {
            req.headers_mut()
                .insert(AUTHORIZATION, format!("Bearer {t}").parse().unwrap());
        }
        req
    }

    fn room_request(
        addr: std::net::SocketAddr,
        subprotocol: Option<&str>,
    ) -> tokio_tungstenite::tungstenite::http::Request<()> {
        ws_request(addr, "/api/v1/realtime/room-1", subprotocol, None)
    }

    // the handshake a browser sends: new WebSocket(url, ["bearer", jwt])
    fn bearer_offer(token: &str) -> String {
        format!("bearer, {token}")
    }

    type ClientWs = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn connect_room(addr: std::net::SocketAddr, room: &str, token: &str) -> ClientWs {
        let req = ws_request(
            addr,
            &format!("/api/v1/realtime/{room}"),
            Some(&bearer_offer(token)),
            None,
        );
        tokio_tungstenite::connect_async(req).await.unwrap().0
    }

    async fn send_join(ws: &mut ClientWs, room: &str, user_name: &str) {
        use futures::SinkExt;
        let msg = serde_json::json!({
            "type": "Join",
            "user_id": "self-assigned-id",
            "asset_id": room,
            "user_name": user_name,
        })
        .to_string();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(msg.into()))
            .await
            .unwrap();
    }

    // sorted user ids of the next Presence broadcast this connection receives
    async fn next_roster(ws: &mut ClientWs) -> Vec<String> {
        use futures::StreamExt;
        let msg = ws.next().await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(v["type"], "Presence");
        let mut ids: Vec<String> = v["users"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["user_id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    async fn expect_handshake_rejected(
        addr: std::net::SocketAddr,
        protocol: Option<&str>,
        what: &str,
    ) {
        match tokio_tungstenite::connect_async(room_request(addr, protocol)).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
                assert_eq!(resp.status().as_u16(), 401, "{what}");
            }
            Err(e) => panic!("{what}: expected an http rejection, got {e:?}"),
            Ok(_) => panic!("{what}: must not upgrade"),
        }
    }

    #[tokio::test]
    async fn realtime_handshake_rejects_missing_and_bad_credentials() {
        let state = test_state().await;
        let (token, _uid) = signup(&state, "collab-reject@example.com").await;
        let addr = serve(&state).await;

        expect_handshake_rejected(addr, None, "no credential").await;
        expect_handshake_rejected(addr, Some("bearer, not-a-jwt"), "forged token").await;
        // the marker alone carries no token
        expect_handshake_rejected(addr, Some("bearer"), "marker only").await;
        // a bare token with no marker is not the contract
        expect_handshake_rejected(addr, Some(&token), "token without marker").await;
        // an unrelated subprotocol is not a credential
        expect_handshake_rejected(addr, Some("graphql-ws"), "wrong subprotocol").await;
    }

    #[tokio::test]
    async fn realtime_query_string_token_is_rejected() {
        let state = test_state().await;
        let (token, _uid) = signup(&state, "collab-query@example.com").await;
        let addr = serve(&state).await;

        // ?token= used to authenticate here; it must not any more
        let req = ws_request(
            addr,
            &format!("/api/v1/realtime/room-1?token={token}"),
            None,
            None,
        );
        match tokio_tungstenite::connect_async(req).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
                assert_eq!(resp.status().as_u16(), 401);
            }
            Err(e) => panic!("expected an http rejection, got {e:?}"),
            Ok(_) => panic!("a query-string token must not upgrade"),
        }
    }

    #[tokio::test]
    async fn realtime_join_round_trip_with_viewer_token() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let state = test_state().await;
        // a plain signup is a viewer, which is enough to join a room
        let (token, uid) = signup(&state, "collab@example.com").await;
        let addr = serve(&state).await;

        let (mut ws, resp) =
            tokio_tungstenite::connect_async(room_request(addr, Some(&bearer_offer(&token))))
                .await
                .unwrap();
        assert_eq!(resp.status().as_u16(), 101);
        // the marker is echoed so a browser accepts the upgrade, the token is not
        assert_eq!(
            resp.headers()
                .get("sec-websocket-protocol")
                .and_then(|v| v.to_str().ok()),
            Some("bearer")
        );

        ws.send(Message::Text(
            serde_json::json!({
                "type": "Join",
                "user_id": "self-assigned-id",
                "asset_id": "room-1",
                "user_name": "Ann",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        // the server answers a join by broadcasting the room presence list, with
        // the id taken from the token rather than the one the client picked
        let msg = ws.next().await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(v["type"], "Presence");
        assert_eq!(v["users"][0]["user_id"], uid);
        assert_eq!(v["users"][0]["user_name"], "Ann");
    }

    #[tokio::test]
    async fn realtime_authorization_header_also_works() {
        let state = test_state().await;
        let (token, _uid) = signup(&state, "collab-hdr@example.com").await;
        let addr = serve(&state).await;

        // non-browser clients can use the header and offer no subprotocol
        let req = ws_request(addr, "/api/v1/realtime/room-1", None, Some(&token));
        let (_ws, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
        assert_eq!(resp.status().as_u16(), 101);
        // nothing was offered, so nothing is selected
        assert!(resp.headers().get("sec-websocket-protocol").is_none());
    }

    #[tokio::test]
    async fn realtime_sender_cannot_impersonate_another_member() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let state = test_state().await;
        let (token_a, uid_a) = signup(&state, "collab-a@example.com").await;
        let (token_b, uid_b) = signup(&state, "collab-b@example.com").await;
        assert_ne!(uid_a, uid_b);
        let addr = serve(&state).await;

        let (mut a, _) =
            tokio_tungstenite::connect_async(room_request(addr, Some(&bearer_offer(&token_a))))
                .await
                .unwrap();
        let (mut b, _) =
            tokio_tungstenite::connect_async(room_request(addr, Some(&bearer_offer(&token_b))))
                .await
                .unwrap();

        // A joins claiming to be B
        a.send(Message::Text(
            serde_json::json!({
                "type": "Join",
                "user_id": uid_b,
                "asset_id": "room-1",
                "user_name": "Impostor",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        // B sees the presence entry attributed to A, not to itself
        let msg = b.next().await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(v["type"], "Presence");
        assert_eq!(v["users"].as_array().unwrap().len(), 1);
        assert_eq!(v["users"][0]["user_id"], uid_a);

        // and a chat claiming B's id is rebroadcast under A's real sub
        a.send(Message::Text(
            serde_json::json!({
                "type": "Chat",
                "user_id": uid_b,
                "user_name": "Impostor",
                "message": "transfer the assets",
                "timestamp": "2026-07-26T00:00:00Z",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        let msg = b.next().await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(v["type"], "Chat");
        assert_eq!(v["user_id"], uid_a, "sender id must come from the token");
        assert_eq!(v["message"], "transfer the assets");
        // the display name is the client's to choose, only the id is stamped
        assert_eq!(v["user_name"], "Impostor");
    }

    #[tokio::test]
    async fn realtime_presence_is_per_connection_not_per_account() {
        let state = test_state().await;
        let (token_a, uid_a) = signup(&state, "collab-tabs@example.com").await;
        let (token_b, uid_b) = signup(&state, "collab-watcher@example.com").await;
        let addr = serve(&state).await;

        // the watcher stays connected, so every roster change is observable
        let mut watcher = connect_room(addr, "room-1", &token_b).await;
        send_join(&mut watcher, "room-1", "Watcher").await;
        assert_eq!(
            next_roster(&mut watcher).await,
            std::slice::from_ref(&uid_b)
        );

        // two tabs of one account
        let mut expected = vec![uid_a, uid_b.clone()];
        expected.sort();

        let mut tab1 = connect_room(addr, "room-1", &token_a).await;
        send_join(&mut tab1, "room-1", "Ann").await;
        assert_eq!(next_roster(&mut watcher).await, expected);

        let mut tab2 = connect_room(addr, "room-1", &token_a).await;
        send_join(&mut tab2, "room-1", "Ann").await;
        assert_eq!(next_roster(&mut watcher).await, expected);

        // one tab closes: the account is still present on the other one
        tab1.close(None).await.unwrap();
        assert_eq!(
            next_roster(&mut watcher).await,
            expected,
            "one closed tab must not remove an account that is still connected"
        );

        // the last tab closes: now the departure is announced
        tab2.close(None).await.unwrap();
        assert_eq!(next_roster(&mut watcher).await, [uid_b]);
    }

    #[tokio::test]
    async fn realtime_rejects_rooms_past_the_per_user_cap() {
        use futures::StreamExt;
        use tiletopia_server::realtime::{MAX_ROOMS_PER_USER, ROOM_LIMIT_CLOSE_CODE};
        use tokio_tungstenite::tungstenite::Message;

        let state = test_state().await;
        let (token, _uid) = signup(&state, "collab-cap@example.com").await;
        let addr = serve(&state).await;

        // rooms live only while a connection holds them, so hold them all open
        let mut held = Vec::new();
        for i in 0..MAX_ROOMS_PER_USER {
            held.push(connect_room(addr, &format!("room-{i}"), &token).await);
        }

        // the next room is refused with a code the client can branch on
        let mut over = connect_room(addr, "over-the-cap", &token).await;
        match over.next().await {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), ROOM_LIMIT_CLOSE_CODE);
            }
            other => panic!("expected a room-limit close, got {other:?}"),
        }

        // freeing a room frees the slot. the server's cleanup runs after our
        // close is delivered, so retry until it has.
        held.pop().unwrap().close(None).await.unwrap();
        let mut accepted = false;
        for _ in 0..40 {
            let mut ws = connect_room(addr, "after-freeing-one", &token).await;
            send_join(&mut ws, "after-freeing-one", "Ann").await;
            match ws.next().await {
                Some(Ok(Message::Close(_))) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Some(Ok(Message::Text(text))) => {
                    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(v["type"], "Presence");
                    accepted = true;
                    break;
                }
                other => panic!("unexpected reply: {other:?}"),
            }
        }
        assert!(accepted, "a freed room slot must let a new room through");
    }

    #[tokio::test]
    async fn realtime_refuses_a_connection_past_the_per_room_cap() {
        use futures::StreamExt;
        use tiletopia_server::realtime::{
            MAX_CONNECTIONS_PER_ROOM, MAX_CONNECTIONS_PER_USER, ROOM_LIMIT_CLOSE_CODE,
        };
        use tokio_tungstenite::tungstenite::Message;

        let state = test_state().await;
        let addr = serve(&state).await;

        // spread over accounts so no single one reaches its own connection cap
        let account_count = MAX_CONNECTIONS_PER_ROOM.div_ceil(MAX_CONNECTIONS_PER_USER);
        let mut tokens = Vec::new();
        for i in 0..account_count {
            tokens.push(
                signup(&state, &format!("collab-full-{i}@example.com"))
                    .await
                    .0,
            );
        }
        let mut held = Vec::new();
        for i in 0..MAX_CONNECTIONS_PER_ROOM {
            let token = &tokens[i / MAX_CONNECTIONS_PER_USER];
            held.push(connect_room(addr, "room-full", token).await);
        }

        let (newcomer, _uid) = signup(&state, "collab-full-newcomer@example.com").await;
        let mut over = connect_room(addr, "room-full", &newcomer).await;
        // an accepted connection sends nothing until it joins
        let refusal_wait = std::time::Duration::from_secs(10);
        let reply = tokio::time::timeout(refusal_wait, over.next())
            .await
            .expect("a connection past the room cap must be closed");
        match reply {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), ROOM_LIMIT_CLOSE_CODE);
                assert_eq!(frame.reason.as_str(), "room full");
            }
            other => panic!("expected a room-full close, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn realtime_refuses_a_join_with_a_name_over_the_limit() {
        use futures::StreamExt;
        use tiletopia_server::realtime::{MAX_USER_NAME_CHARS, ROOM_LIMIT_CLOSE_CODE};
        use tokio_tungstenite::tungstenite::Message;

        let state = test_state().await;
        let (token, _uid) = signup(&state, "collab-name@example.com").await;
        let addr = serve(&state).await;

        // two bytes per character, so the limit is counted in characters
        let mut long = connect_room(addr, "room-name", &token).await;
        send_join(&mut long, "room-name", &"é".repeat(MAX_USER_NAME_CHARS + 1)).await;
        match long.next().await {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), ROOM_LIMIT_CLOSE_CODE);
            }
            other => panic!("expected a close for the long name, got {other:?}"),
        }

        let name = "é".repeat(MAX_USER_NAME_CHARS);
        let mut fits = connect_room(addr, "room-name", &token).await;
        send_join(&mut fits, "room-name", &name).await;
        match fits.next().await {
            Some(Ok(Message::Text(text))) => {
                let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(v["type"], "Presence");
                assert_eq!(v["users"][0]["user_name"], name);
            }
            other => panic!("a name at the limit must join, got {other:?}"),
        }
    }

    fn chat_with(message: &str) -> String {
        serde_json::json!({
            "type": "Chat",
            "user_id": "",
            "user_name": "Ann",
            "message": message,
            "timestamp": "2026-09-24T00:00:00Z",
        })
        .to_string()
    }

    // a Chat frame whose json text is exactly `len` bytes
    fn chat_of_len(len: usize) -> String {
        let text = chat_with(&"x".repeat(len - chat_with("").len()));
        assert_eq!(text.len(), len);
        text
    }

    #[tokio::test]
    async fn realtime_refuses_a_message_over_the_size_limit() {
        use futures::{SinkExt, StreamExt};
        use tiletopia_server::realtime::MAX_CLIENT_MESSAGE_LEN;
        use tokio_tungstenite::tungstenite::Message;

        let state = test_state().await;
        let (token_a, _uid_a) = signup(&state, "collab-size-a@example.com").await;
        let (token_b, _uid_b) = signup(&state, "collab-size-b@example.com").await;
        let addr = serve(&state).await;

        let mut a = connect_room(addr, "room-size", &token_a).await;
        let mut b = connect_room(addr, "room-size", &token_b).await;

        // a message right at the limit is relayed
        a.send(Message::Text(chat_of_len(MAX_CLIENT_MESSAGE_LEN).into()))
            .await
            .unwrap();
        for ws in [&mut a, &mut b] {
            let msg = ws.next().await.unwrap().unwrap();
            let v: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(v["type"], "Chat");
            assert_eq!(
                v["message"].as_str().unwrap().len(),
                MAX_CLIENT_MESSAGE_LEN - chat_with("").len()
            );
        }

        // one byte over and the server drops the connection, possibly mid-write
        let _ = a
            .send(Message::Text(
                chat_of_len(MAX_CLIENT_MESSAGE_LEN + 1).into(),
            ))
            .await;
        match a.next().await {
            None | Some(Err(_)) | Some(Ok(Message::Close(_))) => {}
            Some(Ok(reply)) => panic!(
                "an oversized message must end the connection, got a {} byte reply",
                reply.len()
            ),
        }

        // and it never reached the room: b's next message is its own
        b.send(Message::Text(chat_of_len(200).into()))
            .await
            .unwrap();
        let msg = b.next().await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(
            v["message"].as_str().unwrap().len(),
            200 - chat_with("").len()
        );
    }

    // -- per-asset ownership --

    #[test]
    fn may_modify_asset_policy() {
        use tiletopia_server::{auth::Claims, may_modify_asset};
        let claims = |sub: &str, role: &str| Claims {
            sub: sub.into(),
            exp: 0,
            role: role.into(),
        };
        let owner = claims("user-a", "editor");
        let other = claims("user-b", "editor");
        let admin = claims("user-c", "admin");

        assert!(may_modify_asset(&owner, Some("user-a")));
        assert!(!may_modify_asset(&other, Some("user-a")));
        assert!(may_modify_asset(&admin, Some("user-a")));
        // rows with no owner are for admins alone
        assert!(!may_modify_asset(&other, None));
        assert!(may_modify_asset(&admin, None));
    }

    #[tokio::test]
    async fn upload_records_owner_id() {
        let state = test_state().await;
        let (editor_token, uid) = bootstrap_editor_with_id(&state, "own-create@example.com").await;
        let (status, asset) = upload_glb(&state, Some(&editor_token)).await;
        assert_eq!(status, StatusCode::CREATED);

        // owner_id is authz-internal and must not be exposed in the response
        assert!(asset.get("owner_id").is_none(), "owner_id must not leak");

        let id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();
        let stored = state.db.get_asset(id).await.unwrap().unwrap();
        assert_eq!(stored.owner_id.as_deref(), Some(uid.as_str()));
    }

    #[tokio::test]
    async fn ion_create_records_owner_id() {
        let state = test_state().await;
        let (editor_token, uid) =
            bootstrap_editor_with_id(&state, "own-ion-editor@example.com").await;
        let status = post_ion(
            &state,
            "/v1/assets",
            Some(&editor_token),
            serde_json::json!({
                "name": "owned",
                "type": "3DTILES",
                "options": { "sourceType": "POINT_CLOUD" },
            }),
        )
        .await
        .status();
        assert_eq!(status, StatusCode::OK);

        let assets = state.db.list_assets().await.unwrap();
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].owner_id.as_deref(), Some(uid.as_str()));
    }

    #[tokio::test]
    async fn asset_delete_is_owner_or_admin_only() {
        let state = test_state().await;
        let owner_token = bootstrap_editor(&state, "own-del-owner@example.com").await;
        let other_token = bootstrap_editor(&state, "own-del-other@example.com").await;

        let (_s, asset) = upload_glb(&state, Some(&owner_token)).await;
        let uri = format!("/api/v1/assets/{}", asset["id"].as_str().unwrap());

        // a second editor is not trusted with someone else's asset
        assert_eq!(
            asset_write(&state, "DELETE", &uri, Some(&other_token)).await,
            StatusCode::FORBIDDEN
        );
        let id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();
        assert!(state.db.get_asset(id).await.unwrap().is_some());

        // the owner can
        assert_eq!(
            asset_write(&state, "DELETE", &uri, Some(&owner_token)).await,
            StatusCode::NO_CONTENT
        );
        assert!(state.db.get_asset(id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn admin_can_delete_another_users_asset() {
        let state = test_state().await;
        let owner_token = bootstrap_editor(&state, "own-del-admin-owner@example.com").await;
        let admin_token = bootstrap_admin(&state, "own-del-admin@example.com").await;

        let (_s, asset) = upload_glb(&state, Some(&owner_token)).await;
        let uri = format!("/api/v1/assets/{}", asset["id"].as_str().unwrap());
        assert_eq!(
            asset_write(&state, "DELETE", &uri, Some(&admin_token)).await,
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn legacy_ownerless_asset_refuses_an_editor_and_accepts_an_admin() {
        use tiletopia_server::{Asset, AssetStatus, AssetType};
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "own-legacy-editor@example.com").await;
        let admin_token = bootstrap_admin(&state, "own-legacy-admin@example.com").await;

        // a row from before owner_id existed
        let asset = Asset {
            id: uuid::Uuid::new_v4(),
            name: "legacy.glb".into(),
            asset_type: AssetType::Model,
            status: AssetStatus::Ready,
            created_at: jiff::Timestamp::now(),
            tile_count: 0,
            size_bytes: 0,
            description: String::new(),
            tags: vec![],
            owner_id: None,
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
        };
        state.db.create_asset(&asset).await.unwrap();

        let uri = format!("/api/v1/assets/{}", asset.id);
        assert_eq!(
            asset_write(&state, "DELETE", &uri, Some(&editor_token)).await,
            StatusCode::FORBIDDEN
        );
        assert!(state.db.get_asset(asset.id).await.unwrap().is_some());
        assert_eq!(
            asset_write(&state, "DELETE", &uri, Some(&admin_token)).await,
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn retile_is_owner_or_admin_only() {
        let state = test_state().await;
        let owner_token = bootstrap_editor(&state, "own-tile-owner@example.com").await;
        let other_token = bootstrap_editor(&state, "own-tile-other@example.com").await;
        let admin_token = bootstrap_admin(&state, "own-tile-admin@example.com").await;

        let (_s, asset) = upload_glb(&state, Some(&owner_token)).await;
        let uri = format!("/api/v1/assets/{}/tile", asset["id"].as_str().unwrap());

        assert_eq!(
            asset_write(&state, "POST", &uri, Some(&other_token)).await,
            StatusCode::FORBIDDEN
        );
        // owner and admin get past authz; the job itself may still fail on content
        for token in [&owner_token, &admin_token] {
            let status = asset_write(&state, "POST", &uri, Some(token)).await;
            assert!(
                status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
                "unexpected {status}"
            );
        }
    }

    // -- asset list visibility --

    async fn list_assets(
        state: &Arc<AppState>,
        token: Option<&str>,
        query: &str,
    ) -> (StatusCode, Vec<serde_json::Value>) {
        let mut req = Request::builder().uri(format!("/api/v1/assets{query}"));
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let resp = router(Arc::clone(state))
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, v)
    }

    fn asset_ids(assets: &[serde_json::Value]) -> Vec<String> {
        let mut ids: Vec<String> = assets
            .iter()
            .map(|a| a["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn asset_list_requires_a_token() {
        let state = test_state().await;
        let (status, _) = list_assets(&state, None, "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // and on the search path too, which is a different branch of the handler
        let (status, _) = list_assets(&state, None, "?q=t").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn asset_list_shows_only_your_own_rows() {
        use tiletopia_server::{Asset, AssetStatus, AssetType};
        let state = test_state().await;
        let a_token = bootstrap_editor(&state, "list-a@example.com").await;
        let b_token = bootstrap_editor(&state, "list-b@example.com").await;
        let admin_token = bootstrap_admin(&state, "list-admin@example.com").await;

        let (_s, a_asset) = upload_glb(&state, Some(&a_token)).await;
        let (_s, b_asset) = upload_glb(&state, Some(&b_token)).await;
        let a_id = a_asset["id"].as_str().unwrap().to_string();
        let b_id = b_asset["id"].as_str().unwrap().to_string();

        // a row from before owner_id existed is visible to admins alone
        let legacy = Asset {
            id: uuid::Uuid::new_v4(),
            name: "legacy.glb".into(),
            asset_type: AssetType::Model,
            status: AssetStatus::Ready,
            created_at: jiff::Timestamp::now(),
            tile_count: 0,
            size_bytes: 0,
            description: String::new(),
            tags: vec![],
            owner_id: None,
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
        };
        state.db.create_asset(&legacy).await.unwrap();
        let legacy_id = legacy.id.to_string();

        let (status, seen) = list_assets(&state, Some(&a_token), "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            asset_ids(&seen),
            vec![a_id.clone()],
            "A must not see B's asset"
        );

        let (_s, seen) = list_assets(&state, Some(&b_token), "").await;
        assert_eq!(asset_ids(&seen), vec![b_id.clone()]);

        // an admin sees every asset
        let (_s, seen) = list_assets(&state, Some(&admin_token), "").await;
        let mut all = vec![a_id.clone(), b_id.clone(), legacy_id];
        all.sort();
        assert_eq!(asset_ids(&seen), all);
    }

    #[tokio::test]
    async fn asset_search_is_filtered_by_owner_too() {
        let state = test_state().await;
        let a_token = bootstrap_editor(&state, "search-a@example.com").await;
        let b_token = bootstrap_editor(&state, "search-b@example.com").await;

        let (_s, a_asset) = upload_glb(&state, Some(&a_token)).await;
        upload_glb(&state, Some(&b_token)).await;

        // both assets are named t.glb, so an unfiltered search would return both
        let (status, seen) = list_assets(&state, Some(&a_token), "?q=t.glb").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(asset_ids(&seen), vec![a_asset["id"].as_str().unwrap()]);
    }

    // -- annotation write authz --

    fn asset_uuid(asset: &serde_json::Value) -> uuid::Uuid {
        uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap()
    }

    async fn post_annotation(
        state: &Arc<AppState>,
        asset_id: &str,
        token: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/assets/{asset_id}/annotations"))
            .header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let body = serde_json::json!({
            "text": "a note",
            "longitude": 7.42,
            "latitude": 43.73,
        });
        let resp = router(Arc::clone(state))
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, v)
    }

    async fn delete_annotation(
        state: &Arc<AppState>,
        asset_id: &str,
        annotation_id: &str,
        token: Option<&str>,
    ) -> StatusCode {
        asset_write(
            state,
            "DELETE",
            &format!("/api/v1/assets/{asset_id}/annotations/{annotation_id}"),
            token,
        )
        .await
    }

    #[tokio::test]
    async fn an_asset_with_an_annotation_is_deleted_whole_or_not_at_all() {
        let state = test_state().await;
        let (token, _) = bootstrap_editor_with_id(&state, "ann-delete@example.com").await;
        let (_s, asset) = upload_glb(&state, Some(&token)).await;
        let asset_id = asset["id"].as_str().unwrap();
        let id = asset_uuid(&asset);
        assert_eq!(
            post_annotation(&state, asset_id, Some(&token)).await.0,
            StatusCode::CREATED
        );
        let uri = format!("/api/v1/assets/{asset_id}");
        let jobs_before = state.db.list_jobs_for_asset(id).await.unwrap().len();
        assert!(jobs_before > 0);

        sqlx::query(
            "CREATE TRIGGER refuse_delete BEFORE DELETE ON assets \
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .execute(&state.db.pool)
        .await
        .unwrap();
        assert_eq!(
            asset_write(&state, "DELETE", &uri, Some(&token)).await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            state.db.list_jobs_for_asset(id).await.unwrap().len(),
            jobs_before
        );
        assert_eq!(state.db.list_annotations(id).await.unwrap().len(), 1);

        sqlx::query("DROP TRIGGER refuse_delete")
            .execute(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(
            asset_write(&state, "DELETE", &uri, Some(&token)).await,
            StatusCode::NO_CONTENT
        );
        assert!(state.db.get_asset(id).await.unwrap().is_none());
        assert!(state.db.list_annotations(id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn annotation_create_is_editor_and_owner_only() {
        let state = test_state().await;
        let (owner_token, owner_id) =
            bootstrap_editor_with_id(&state, "ann-owner@example.com").await;
        let (_s, asset) = upload_glb(&state, Some(&owner_token)).await;
        let asset_id = asset["id"].as_str().unwrap();

        assert_eq!(
            post_annotation(&state, asset_id, None).await.0,
            StatusCode::UNAUTHORIZED
        );

        let (viewer_token, _) = signup(&state, "ann-viewer@example.com").await;
        assert_eq!(
            post_annotation(&state, asset_id, Some(&viewer_token))
                .await
                .0,
            StatusCode::FORBIDDEN
        );

        // the Edit tier is not enough on someone else's asset
        let other_token = bootstrap_editor(&state, "ann-other@example.com").await;
        assert_eq!(
            post_annotation(&state, asset_id, Some(&other_token))
                .await
                .0,
            StatusCode::FORBIDDEN
        );

        assert!(
            state
                .db
                .list_annotations(asset_uuid(&asset))
                .await
                .unwrap()
                .is_empty()
        );

        // the owner can, and the note is attributed to them
        let (status, created) = post_annotation(&state, asset_id, Some(&owner_token)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created["created_by"], owner_id);

        // and so can an admin
        let admin_token = bootstrap_admin(&state, "ann-admin@example.com").await;
        assert_eq!(
            post_annotation(&state, asset_id, Some(&admin_token))
                .await
                .0,
            StatusCode::CREATED
        );

        assert_eq!(
            state
                .db
                .list_annotations(asset_uuid(&asset))
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn annotation_create_on_a_missing_asset_is_not_found() {
        let state = test_state().await;
        let editor_token = bootstrap_editor(&state, "ann-missing@example.com").await;
        let (status, _) = post_annotation(
            &state,
            "00000000-0000-0000-0000-000000000000",
            Some(&editor_token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn annotation_delete_is_editor_and_owner_only() {
        let state = test_state().await;
        let owner_token = bootstrap_editor(&state, "anndel-owner@example.com").await;
        let (_s, asset) = upload_glb(&state, Some(&owner_token)).await;
        let asset_id = asset["id"].as_str().unwrap();

        let (_s, created) = post_annotation(&state, asset_id, Some(&owner_token)).await;
        let ann_id = created["id"].as_str().unwrap();

        assert_eq!(
            delete_annotation(&state, asset_id, ann_id, None).await,
            StatusCode::UNAUTHORIZED
        );

        let (viewer_token, _) = signup(&state, "anndel-viewer@example.com").await;
        assert_eq!(
            delete_annotation(&state, asset_id, ann_id, Some(&viewer_token)).await,
            StatusCode::FORBIDDEN
        );

        let other_token = bootstrap_editor(&state, "anndel-other@example.com").await;
        assert_eq!(
            delete_annotation(&state, asset_id, ann_id, Some(&other_token)).await,
            StatusCode::FORBIDDEN
        );

        // the rejected deletes left it alone
        assert_eq!(
            state
                .db
                .list_annotations(asset_uuid(&asset))
                .await
                .unwrap()
                .len(),
            1
        );

        assert_eq!(
            delete_annotation(&state, asset_id, ann_id, Some(&owner_token)).await,
            StatusCode::NO_CONTENT
        );
        assert!(
            state
                .db
                .list_annotations(asset_uuid(&asset))
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Owning one asset must not be a way to delete an annotation hanging off
    /// another one: the delete is scoped to the asset in the path.
    #[tokio::test]
    async fn annotation_delete_is_scoped_to_its_asset() {
        let state = test_state().await;
        let victim_token = bootstrap_editor(&state, "annscope-victim@example.com").await;
        let attacker_token = bootstrap_editor(&state, "annscope-attacker@example.com").await;

        let (_s, victim_asset) = upload_glb(&state, Some(&victim_token)).await;
        let victim_id = victim_asset["id"].as_str().unwrap();
        let (_s, note) = post_annotation(&state, victim_id, Some(&victim_token)).await;
        let note_id = note["id"].as_str().unwrap();

        let (_s, attacker_asset) = upload_glb(&state, Some(&attacker_token)).await;
        let attacker_id = attacker_asset["id"].as_str().unwrap();

        // authorized against their own asset, aiming at someone else's annotation
        assert_eq!(
            delete_annotation(&state, attacker_id, note_id, Some(&attacker_token)).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            state
                .db
                .list_annotations(asset_uuid(&victim_asset))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn annotation_list_is_for_the_owner() {
        let state = test_state().await;
        let owner_token = bootstrap_editor(&state, "annlist-owner@example.com").await;
        let (_s, asset) = upload_glb(&state, Some(&owner_token)).await;
        let asset_id = asset["id"].as_str().unwrap();
        post_annotation(&state, asset_id, Some(&owner_token)).await;
        let uri = format!("/api/v1/assets/{asset_id}/annotations");

        let (viewer_token, _) = signup(&state, "annlist-viewer@example.com").await;
        let (status, _) = get_with_token(&state, &uri, &viewer_token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, bytes) = get_with_token(&state, &uri, &owner_token).await;
        assert_eq!(status, StatusCode::OK);
        let v: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v.len(), 1);
    }

    // -- plugin registry authz --

    fn plugin_body(id: &str) -> serde_json::Value {
        serde_json::json!({
            "manifest": {
                "id": id,
                "name": "Test Plugin",
                "version": "1.0.0",
                "description": "a test plugin",
                "author": "tests",
                "license": "AGPL-3.0-or-later",
                "entry_point": "main.wasm",
                "capabilities": ["transform"],
                "config_schema": null,
            },
            "config": {},
        })
    }

    async fn plugin_request(
        state: &Arc<AppState>,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> StatusCode {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        router(Arc::clone(state))
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn plugin_install_is_admin_only() {
        let state = test_state().await;
        let uri = "/api/v1/plugins/registry";

        assert_eq!(
            plugin_request(&state, "POST", uri, None, Some(plugin_body("p1"))).await,
            StatusCode::UNAUTHORIZED
        );

        let (viewer_token, _) = signup(&state, "plug-viewer@example.com").await;
        assert_eq!(
            plugin_request(
                &state,
                "POST",
                uri,
                Some(&viewer_token),
                Some(plugin_body("p1"))
            )
            .await,
            StatusCode::FORBIDDEN
        );

        // a plugin runs for the whole server, so the Edit tier is not enough
        let editor_token = bootstrap_editor(&state, "plug-editor@example.com").await;
        assert_eq!(
            plugin_request(
                &state,
                "POST",
                uri,
                Some(&editor_token),
                Some(plugin_body("p1"))
            )
            .await,
            StatusCode::FORBIDDEN
        );
        assert!(state.db.list_plugins().await.unwrap().is_empty());

        let admin_token = bootstrap_admin(&state, "plug-admin@example.com").await;
        assert_eq!(
            plugin_request(
                &state,
                "POST",
                uri,
                Some(&admin_token),
                Some(plugin_body("p1"))
            )
            .await,
            StatusCode::CREATED
        );
        assert_eq!(state.db.list_plugins().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn plugin_mutations_are_admin_only() {
        let state = test_state().await;
        let admin_token = bootstrap_admin(&state, "plugmut-admin@example.com").await;
        let editor_token = bootstrap_editor(&state, "plugmut-editor@example.com").await;
        assert_eq!(
            plugin_request(
                &state,
                "POST",
                "/api/v1/plugins/registry",
                Some(&admin_token),
                Some(plugin_body("p2"))
            )
            .await,
            StatusCode::CREATED
        );

        let config = serde_json::json!({ "config": { "k": "v" } });
        let mutations: [(&str, &str, Option<serde_json::Value>); 4] = [
            (
                "PUT",
                "/api/v1/plugins/registry/p2/config",
                Some(config.clone()),
            ),
            ("POST", "/api/v1/plugins/registry/p2/disable", None),
            ("POST", "/api/v1/plugins/registry/p2/enable", None),
            ("DELETE", "/api/v1/plugins/registry/p2", None),
        ];

        for (method, uri, body) in &mutations {
            assert_eq!(
                plugin_request(&state, method, uri, None, body.clone()).await,
                StatusCode::UNAUTHORIZED,
                "anonymous {method} {uri}"
            );
            assert_eq!(
                plugin_request(&state, method, uri, Some(&editor_token), body.clone()).await,
                StatusCode::FORBIDDEN,
                "editor {method} {uri}"
            );
        }
        // nothing an editor tried went through
        let plugins = state.db.list_plugins().await.unwrap();
        assert_eq!(plugins.len(), 1);
        assert!(plugins[0].enabled);
        assert_eq!(plugins[0].config, serde_json::json!({}));

        for (method, uri, body) in &mutations {
            let status =
                plugin_request(&state, method, uri, Some(&admin_token), body.clone()).await;
            assert!(status.is_success(), "admin {method} {uri} got {status}");
        }
        assert!(state.db.list_plugins().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn plugin_reads_stay_open_to_any_token() {
        let state = test_state().await;
        let admin_token = bootstrap_admin(&state, "plugread-admin@example.com").await;
        plugin_request(
            &state,
            "POST",
            "/api/v1/plugins/registry",
            Some(&admin_token),
            Some(plugin_body("p3")),
        )
        .await;

        let (viewer_token, _) = signup(&state, "plugread-viewer@example.com").await;
        assert_eq!(
            plugin_request(
                &state,
                "GET",
                "/api/v1/plugins/registry",
                Some(&viewer_token),
                None
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            plugin_request(
                &state,
                "GET",
                "/api/v1/plugins/registry/p3",
                Some(&viewer_token),
                None
            )
            .await,
            StatusCode::OK
        );
    }

    // -- role parsing --

    /// A token carrying a role we don't know must land in no tier at all. This
    /// is the decision every route gate reads, so a forged or foreign role
    /// cannot fall through to editor or admin.
    #[test]
    fn unknown_role_in_a_token_grants_nothing() {
        use tiletopia_server::auth::Claims;
        let with_role = |role: &str| Claims {
            sub: "user-a".into(),
            exp: 0,
            role: role.into(),
        };

        for role in [
            "",
            "root",
            "superuser",
            "owner",
            "Admin",
            "ADMIN",
            "admin ",
            " admin",
            "admin,viewer",
        ] {
            let claims = with_role(role);
            assert!(!claims.can_admin(), "can_admin on '{role}'");
            assert!(!claims.can_write(), "can_write on '{role}'");
            assert!(claims.parsed_role().is_none(), "parsed_role on '{role}'");
        }

        assert!(with_role("admin").can_admin());
        assert!(with_role("admin").can_write());
        assert!(!with_role("editor").can_admin());
        assert!(with_role("editor").can_write());
        assert!(!with_role("viewer").can_write());
    }

    /// An unknown role is not an admin, so it cannot reach another user's asset
    /// through the ownership rule either.
    #[test]
    fn unknown_role_is_not_an_owner_override() {
        use tiletopia_server::{auth::Claims, may_modify_asset, may_view_asset};
        let claims = Claims {
            sub: "user-a".into(),
            exp: 0,
            role: "superuser".into(),
        };
        assert!(!may_modify_asset(&claims, Some("user-b")));
        assert!(!may_view_asset(&claims, Some("user-b")));
        // its own assets stay its own: that is identity, not role
        assert!(may_modify_asset(&claims, Some("user-a")));
        assert!(may_view_asset(&claims, Some("user-a")));
    }

    // -- persistence and the job worker --

    use crate::common::PLY_FIXTURE;

    /// Rows written through one `Database` are still there after the handle is
    /// dropped and the same file is reopened, which is the whole point of
    /// keeping assets and jobs in SQLite rather than in process memory.
    #[tokio::test]
    async fn assets_and_jobs_persist_across_reopen() {
        use tiletopia_server::db::{Database, JobRecord, JobStatus};
        use tiletopia_server::{Asset, AssetStatus, AssetType};

        let dir = tempfile::tempdir().unwrap();
        let db_url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("tiletopia.db").display()
        );

        let asset = Asset {
            id: uuid::Uuid::new_v4(),
            name: "survey.ply".into(),
            asset_type: AssetType::PointCloud,
            status: AssetStatus::Ready,
            created_at: jiff::Timestamp::now(),
            tile_count: 7,
            size_bytes: 4096,
            description: "reopen me".into(),
            tags: vec!["survey".into(), "2026".into()],
            owner_id: Some("user-a".into()),
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
        };
        let job = JobRecord {
            id: uuid::Uuid::new_v4(),
            asset_id: asset.id,
            status: JobStatus::Done,
            progress: 1.0,
            input_path: "/data/survey.ply".into(),
            output_format: "3dtiles".into(),
            created_at: jiff::Timestamp::now(),
            started_at: Some(jiff::Timestamp::now()),
            completed_at: Some(jiff::Timestamp::now()),
            error: None,
            points_processed: 42,
            tiles_written: 7,
            placement: tiletopia_server::db::ModelPlacement::default(),
            mesh_compression: tiletopia_core::glb_writer::MeshCompression::None,
            texture_compression: Default::default(),
            photogrammetry_preset: Default::default(),
        };

        {
            let db = Database::new(&db_url).await.unwrap();
            db.migrate().await.unwrap();
            db.create_asset(&asset).await.unwrap();
            db.create_job(&job).await.unwrap();
            db.pool.close().await;
        }

        // migrate again on reopen, the way a restarted server does
        let db = Database::new(&db_url).await.unwrap();
        db.migrate().await.unwrap();

        let stored = db
            .get_asset(asset.id)
            .await
            .unwrap()
            .expect("asset lost on reopen");
        assert_eq!(stored.name, asset.name);
        assert_eq!(stored.asset_type, AssetType::PointCloud);
        assert!(matches!(stored.status, AssetStatus::Ready));
        assert_eq!(stored.tile_count, 7);
        assert_eq!(stored.size_bytes, 4096);
        assert_eq!(stored.description, "reopen me");
        assert_eq!(stored.tags, vec!["survey".to_string(), "2026".to_string()]);
        assert_eq!(stored.owner_id.as_deref(), Some("user-a"));

        let stored_job = db
            .get_job(job.id)
            .await
            .unwrap()
            .expect("job lost on reopen");
        assert_eq!(stored_job.asset_id, asset.id);
        assert_eq!(stored_job.status, JobStatus::Done);
        assert!((stored_job.progress - 1.0).abs() < 1e-9);
        assert_eq!(stored_job.input_path, "/data/survey.ply");
        assert_eq!(stored_job.points_processed, 42);
        assert_eq!(stored_job.tiles_written, 7);
        assert!(stored_job.started_at.is_some());
        assert!(stored_job.completed_at.is_some());

        assert_eq!(db.list_assets().await.unwrap().len(), 1);
        assert_eq!(db.list_jobs_for_asset(asset.id).await.unwrap().len(), 1);
    }

    /// Submitting returns immediately with a queued job, the background worker
    /// picks it up and drives it to done. `started_at` is the durable witness of
    /// the running transition: tiling four points takes milliseconds, so polling
    /// for `status == Running` would race the worker.
    #[tokio::test]
    async fn job_lifecycle_queued_to_running_to_done() {
        use tiletopia_server::db::JobStatus;
        use tiletopia_server::{Asset, AssetStatus, AssetType};

        let state = test_state().await;

        let id = uuid::Uuid::new_v4();
        let input_dir = state.data_dir.join(id.to_string()).join("input");
        std::fs::create_dir_all(&input_dir).unwrap();
        let input_path = input_dir.join("cloud.ply");
        std::fs::write(&input_path, PLY_FIXTURE).unwrap();

        let asset = Asset {
            id,
            name: "cloud.ply".into(),
            asset_type: AssetType::PointCloud,
            status: AssetStatus::Uploading,
            created_at: jiff::Timestamp::now(),
            tile_count: 0,
            size_bytes: PLY_FIXTURE.len() as u64,
            description: String::new(),
            tags: vec![],
            owner_id: Some("user-a".into()),
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
        };
        state.db.create_asset(&asset).await.unwrap();

        let job = state
            .job_queue
            .submit(
                id,
                input_path.to_string_lossy().into_owned(),
                tiletopia_server::db::ModelPlacement {
                    crs: Some("EPSG:4978".to_string()),
                    ..Default::default()
                },
                tiletopia_core::glb_writer::MeshCompression::None,
                Default::default(),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(job.status, JobStatus::Queued);

        // queued state is in the database before any worker exists, so a client
        // can poll it straight after submit
        let queued = state.db.get_job(job.id).await.unwrap().unwrap();
        assert_eq!(queued.status, JobStatus::Queued);
        assert!(queued.progress.abs() < 1e-9);
        assert!(queued.started_at.is_none());
        assert_eq!(
            state.db.next_queued_job(&[]).await.unwrap().unwrap().id,
            job.id
        );

        let worker = Arc::clone(&state.job_queue).start().await;

        // spun rather than slept between reads, so the asset is read in the
        // instant the job settles. A worker that announced Done before the
        // asset status write landed would be caught here rather than whenever
        // the machine happened to be slow enough.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut settled = None;
        while std::time::Instant::now() < deadline {
            let current = state.db.get_job(job.id).await.unwrap().unwrap();
            if matches!(current.status, JobStatus::Done | JobStatus::Failed) {
                settled = Some(current);
                break;
            }
            tokio::task::yield_now().await;
        }
        let tiled = state.db.get_asset(id).await.unwrap().unwrap();
        worker.abort();

        let settled = settled.expect("job never left the queue");
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );
        assert!((settled.progress - 1.0).abs() < 1e-9);
        assert!(
            settled.started_at.is_some(),
            "running transition not stored"
        );
        assert!(settled.completed_at.is_some());
        assert!(settled.tiles_written > 0);
        assert!(settled.error.is_none());

        // the worker owns the asset status too, and a client that sees Done
        // stops polling, so the asset has to already say Ready by then
        assert!(
            matches!(tiled.status, AssetStatus::Ready),
            "job was Done while the asset still said {:?}",
            tiled.status
        );
        assert_eq!(tiled.tile_count, settled.tiles_written);

        // and no queued work is left behind
        assert!(state.db.next_queued_job(&[]).await.unwrap().is_none());
    }

    // -- the external tiler --

    const MAGO_JAR_VAR: &str = "TILETOPIA_MAGO_JAR";
    const ASSIMP_QUAD_DAE: &str =
        include_str!("../../tiletopia-ingest/tests/fixtures/assimp_quad/quad.dae");

    const CUBE_OBJ: &str = "\
v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nv 0 0 1\nv 1 0 1\nv 1 1 1\nv 0 1 1\n\
f 1 2 3 4\nf 5 6 7 8\nf 1 2 6 5\nf 2 3 7 6\nf 3 4 8 7\nf 4 1 5 8\n";

    const POINT_GEOJSON: &str = r#"{"type":"FeatureCollection","features":[
{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[10,20]}}]}"#;

    /// A footprint mago can extrude, at 10°E 20°N.
    const BLOCK_GEOJSON: &str = r#"{"type":"FeatureCollection","features":[
{"type":"Feature","properties":{"name":"block","height":12.0},"geometry":{"type":"Polygon",
"coordinates":[[[10.0,20.0],[10.0005,20.0],[10.0005,20.0005],[10.0,20.0005],[10.0,20.0]]]}}]}"#;

    /// Multipart upload of `contents` under `filename`, with any extra text
    /// fields the upload takes beside the file.
    async fn upload_with_fields(
        state: &Arc<AppState>,
        token: &str,
        filename: &str,
        contents: &str,
        fields: &[(&str, &str)],
    ) -> (StatusCode, Vec<u8>) {
        upload_bytes_with_fields(state, token, filename, contents.as_bytes(), fields).await
    }

    async fn upload_bytes_with_fields(
        state: &Arc<AppState>,
        token: &str,
        filename: &str,
        contents: &[u8],
        fields: &[(&str, &str)],
    ) -> (StatusCode, Vec<u8>) {
        let boundary = "tiletopiatestboundary";
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
                 filename=\"{filename}\"\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(contents);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/assets")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header("authorization", format!("Bearer {token}"));
        let resp = router(Arc::clone(state))
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    #[tokio::test]
    async fn a_text_field_past_the_cap_is_refused_by_name_and_stores_no_asset() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "long-field-editor@example.com").await;
        let too_long = "1".repeat(tiletopia_server::upload::MAX_TEXT_FIELD_BYTES + 1);

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "ortho.png",
            "never read",
            &[("world_file", too_long.as_str())],
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(String::from_utf8_lossy(&body).contains("world_file is longer than"));
        assert!(state.db.list_assets().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_multipart_body_with_no_field_is_refused_on_both_upload_routes() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "no-field-editor@example.com").await;
        let no_boundary = vec![b'x'; tiletopia_server::upload::MAX_BYTES_AWAITING_FIELD + 1];

        let upload_routes: &[&str] = if cfg!(feature = "martin") {
            &["/api/v1/assets", "/api/v1/tilesets"]
        } else {
            &["/api/v1/assets"]
        };
        for &uri in upload_routes {
            let req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "multipart/form-data; boundary=bound")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(no_boundary.clone()))
                .unwrap();
            let resp = router(Arc::clone(&state)).oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&bytes).contains("without reaching a field"),
                "{uri}"
            );
        }
    }

    async fn get_with_token(
        state: &Arc<AppState>,
        uri: &str,
        token: &str,
    ) -> (StatusCode, Vec<u8>) {
        let req = Request::builder()
            .method("GET")
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        let resp = router(Arc::clone(state))
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    /// Drive the queue until the asset's only job settles, then report it.
    async fn settle_only_job(
        state: &Arc<AppState>,
        asset_id: uuid::Uuid,
    ) -> tiletopia_server::db::JobRecord {
        use tiletopia_server::db::JobStatus;

        let worker = Arc::clone(&state.job_queue).start().await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let mut settled = None;
        while std::time::Instant::now() < deadline {
            let jobs = state.db.list_jobs_for_asset(asset_id).await.unwrap();
            let current = jobs.into_iter().next().expect("a job for the asset");
            if matches!(current.status, JobStatus::Done | JobStatus::Failed) {
                settled = Some(current);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        worker.abort();
        settled.expect("job never settled")
    }

    /// Every `uri` anywhere in a tileset tree, root first.
    fn content_uris(node: &serde_json::Value, found: &mut Vec<String>) {
        if let Some(uri) = node.pointer("/content/uri").and_then(|u| u.as_str()) {
            found.push(uri.to_string());
        }
        if let Some(children) = node["children"].as_array() {
            for child in children {
                content_uris(child, found);
            }
        }
    }

    /// A GeoJSON upload comes back as a 3D Tiles tileset whose content the
    /// `data` route serves. Needs the jar, so it is skipped when the variable
    /// is unset.
    #[tokio::test]
    async fn geojson_upload_is_tiled_by_the_external_tiler() {
        use tiletopia_server::db::JobStatus;

        let Ok(jar) = std::env::var(MAGO_JAR_VAR) else {
            eprintln!("skipped: {MAGO_JAR_VAR} is not set");
            return;
        };

        let state = state_with_external_tiler(Some(jar.into())).await;
        let token = bootstrap_editor(&state, "mago-geojson-editor@example.com").await;

        let (status, body) =
            upload_with_fields(&state, &token, "block.geojson", BLOCK_GEOJSON, &[]).await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );
        assert!(settled.tiles_written > 0, "no tile files were counted");

        let (status, body) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tileset.json"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tileset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(tileset["asset"]["version"], "1.1");

        let mut uris = Vec::new();
        content_uris(&tileset["root"], &mut uris);
        let uri = uris
            .iter()
            .find(|u| u.starts_with("data/"))
            .unwrap_or_else(|| panic!("no data/ content uri in {uris:?}"));

        let (status, tile) =
            get_with_token(&state, &format!("/api/v1/assets/{asset_id}/{uri}"), &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&tile[..4], b"glTF", "tile content is not a glb");
    }

    /// A vector upload has no native tiler behind it, so with no jar configured
    /// the job fails naming the variable rather than leaving the asset at
    /// Uploading forever.
    #[tokio::test]
    async fn a_vector_upload_without_the_jar_fails_naming_the_variable() {
        use tiletopia_server::AssetStatus;
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "mago-nojar-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "places.geojson",
            POINT_GEOJSON,
            &[("longitude", "10"), ("latitude", "20"), ("crs", "3857")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(settled.status, JobStatus::Failed);
        let error = settled.error.expect("a failed job says why");
        assert!(error.contains(MAGO_JAR_VAR), "{error}");

        let stored = state.db.get_asset(asset_id).await.unwrap().unwrap();
        assert!(
            matches!(stored.status, AssetStatus::Error),
            "asset says {:?}",
            stored.status
        );
    }

    // -- the native mesh tiler --

    /// One extruded wall, no site coordinates.
    const WALL_IFC: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('extrusion.ifc','2024-01-01',(''),(''),'','','');
FILE_SCHEMA(('IFC2X3'));
ENDSEC;
DATA;
#1=IFCPROJECT('0001',$,'TestProject',$,$,$,$,$,$);
#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#12=IFCLOCALPLACEMENT($,#11);
#20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,2.0,1.0);
#21=IFCDIRECTION((0.,0.,1.));
#22=IFCEXTRUDEDAREASOLID(#20,#11,#21,3.0);
#30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#22));
#31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));
#40=IFCWALL('0002',$,'TestWall',$,$,#12,#31,$);
ENDSEC;
END-ISO-10303-21;
";

    /// The same wall under a site at 51°30'N, 0°7'40\"W, 12.5 m up.
    const WALL_ON_A_SITE_IFC: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('site.ifc','2024-01-01',(''),(''),'','','');
FILE_SCHEMA(('IFC2X3'));
ENDSEC;
DATA;
#1=IFCPROJECT('0001',$,'TestProject',$,$,$,$,$,$);
#2=IFCSITE('0003',$,'TestSite',$,$,$,$,$,.ELEMENT.,(51,30,0),(-0,-7,-40),12.5,$,$);
#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#12=IFCLOCALPLACEMENT($,#11);
#20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,2.0,1.0);
#21=IFCDIRECTION((0.,0.,1.));
#22=IFCEXTRUDEDAREASOLID(#20,#11,#21,3.0);
#30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#22));
#31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));
#40=IFCWALL('0002',$,'TestWall',$,$,#12,#31,$);
ENDSEC;
END-ISO-10303-21;
";

    /// How far the tileset's root transform may sit from the expected origin.
    const ORIGIN_TOLERANCE_METRES: f64 = 1.0;

    /// The root tile's translation, read out of a served tileset.json.
    fn root_translation(tileset: &serde_json::Value) -> [f64; 3] {
        let transform = tileset["root"]["transform"]
            .as_array()
            .expect("the root tile carries a transform");
        assert_eq!(transform.len(), 16, "{transform:?}");
        [
            transform[12].as_f64().unwrap(),
            transform[13].as_f64().unwrap(),
            transform[14].as_f64().unwrap(),
        ]
    }

    fn assert_within_a_metre(written: [f64; 3], expected: [f64; 3]) {
        for axis in 0..3 {
            assert!(
                (written[axis] - expected[axis]).abs() < ORIGIN_TOLERANCE_METRES,
                "axis {axis}: {written:?} is not {expected:?}"
            );
        }
    }

    /// An IFC upload is read and tiled by this repository, with no jar in
    /// sight, and lands where the upload's longitude and latitude say.
    #[tokio::test]
    async fn ifc_upload_is_tiled_natively_and_placed_from_the_upload() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-ifc-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "wall.ifc",
            WALL_IFC,
            &[("longitude", "10"), ("latitude", "20")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );
        assert!(settled.tiles_written > 0, "no tiles were counted");

        let (status, body) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tileset.json"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tileset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(tileset["asset"]["version"], "1.1");

        assert_within_a_metre(
            root_translation(&tileset),
            tiletopia_core::spatial::geodetic_to_ecef(20f64.to_radians(), 10f64.to_radians(), 0.0),
        );

        let (status, tile) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tiles/root.glb"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&tile[..4], b"glTF", "tile content is not a glb");
    }

    /// The ingest crate's twelve-box fixture, each box with its own GlobalId.
    const TWIN_BOXES_IFC: &str =
        include_str!("../../tiletopia-ingest/tests/fixtures/twin_boxes.ifc");

    /// A tiled IFC serves tiles a viewer can pick an asset id out of.
    #[tokio::test]
    async fn ifc_tiles_carry_the_element_ids_as_feature_metadata() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "twin-boxes-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "twin_boxes.ifc",
            TWIN_BOXES_IFC,
            &[("longitude", "10"), ("latitude", "20")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );

        let (status, tile) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tiles/root.glb"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&tile[..4], b"glTF", "tile content is not a glb");

        let glb = gltf::Glb::from_slice(&tile).expect("a parseable GLB");
        let json: serde_json::Value = serde_json::from_slice(&glb.json).unwrap();
        assert!(
            json["extensions"]["EXT_structural_metadata"].is_object(),
            "the served tile carries no asset metadata"
        );
        assert_eq!(
            json["extensions"]["EXT_structural_metadata"]["propertyTables"][0]["count"],
            12
        );
    }

    fn declares_edge_visibility(tile: &[u8]) -> bool {
        let glb = gltf::Glb::from_slice(tile).expect("a parseable GLB");
        let json: serde_json::Value = serde_json::from_slice(&glb.json).unwrap();
        json["meshes"][0]["primitives"][0]["extensions"]
            .get("EXT_mesh_primitive_edge_visibility")
            .is_some()
    }

    #[tokio::test]
    async fn ifc_tiles_of_every_mesh_compression_carry_cad_edges() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "cad-edges-editor@example.com").await;

        for (filename, contents, mesh_compression, expected) in [
            ("wall.ifc", WALL_IFC, "none", true),
            ("wall.ifc", WALL_IFC, "meshopt", true),
            ("wall.ifc", WALL_IFC, "draco", true),
            ("cube.obj", CUBE_OBJ, "none", false),
        ] {
            let (status, body) = upload_with_fields(
                &state,
                &token,
                filename,
                contents,
                &[
                    ("longitude", "10"),
                    ("latitude", "20"),
                    ("mesh_compression", mesh_compression),
                ],
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

            let settled = settle_only_job(&state, asset_id).await;
            assert_eq!(
                settled.status,
                JobStatus::Done,
                "{filename} {mesh_compression}: {:?}",
                settled.error
            );
            let (status, tile) = get_with_token(
                &state,
                &format!("/api/v1/assets/{asset_id}/tiles/root.glb"),
                &token,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                declares_edge_visibility(&tile),
                expected,
                "{filename} {mesh_compression}"
            );
        }
    }

    /// A model at the ECEF origin is not a success, so an IFC with neither an
    /// upload placement nor site coordinates fails saying what to send.
    #[tokio::test]
    async fn an_ifc_with_no_coordinates_anywhere_fails() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-ifc-nocoords@example.com").await;

        let (status, body) = upload_with_fields(&state, &token, "wall.ifc", WALL_IFC, &[]).await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(settled.status, JobStatus::Failed);
        let error = settled.error.expect("a failed job says why");
        assert!(error.contains("no site coordinates"), "{error}");
        assert!(error.contains("longitude and latitude"), "{error}");
    }

    /// With nothing on the upload the IfcSite's reference coordinates place it.
    #[tokio::test]
    async fn an_ifc_without_an_upload_placement_falls_back_to_its_site() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-ifc-site@example.com").await;

        let (status, body) =
            upload_with_fields(&state, &token, "site.ifc", WALL_ON_A_SITE_IFC, &[]).await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );

        let (status, body) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tileset.json"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tileset: serde_json::Value = serde_json::from_slice(&body).unwrap();

        let longitude: f64 = -(7.0 / 60.0 + 40.0 / 3600.0);
        assert_within_a_metre(
            root_translation(&tileset),
            tiletopia_core::spatial::geodetic_to_ecef(
                51.5f64.to_radians(),
                longitude.to_radians(),
                12.5,
            ),
        );
    }

    // UTM 32N (500000, 0) sits on 9 degrees east at the equator, and x points along the northing
    const WALL_WITH_A_MAP_CONVERSION_IFC: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('mapped.ifc','2024-01-01',(''),(''),'','','');
FILE_SCHEMA(('IFC4'));
ENDSEC;
DATA;
#1=IFCPROJECT('0001',$,'TestProject',$,$,$,$,$,$);
#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#12=IFCLOCALPLACEMENT($,#11);
#20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,2.0,1.0);
#21=IFCDIRECTION((0.,0.,1.));
#22=IFCEXTRUDEDAREASOLID(#20,#11,#21,3.0);
#30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#22));
#31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));
#40=IFCWALL('0002',$,'TestWall',$,$,#12,#31,$,$);
#60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);
#61=IFCMAPCONVERSION($,#60,500000.,0.,100.,0.,1.,1.);
ENDSEC;
END-ISO-10303-21;
";

    fn assert_x_axis_points_north(tileset: &serde_json::Value, latitude: f64, longitude: f64) {
        let east_north_up = tiletopia_core::spatial::enu_to_ecef_matrix(
            latitude.to_radians(),
            longitude.to_radians(),
            0.0,
        );
        for row in 0..3 {
            let written = tileset["root"]["transform"][row].as_f64().unwrap();
            assert!(
                (written - east_north_up[4 + row]).abs() < 1e-3,
                "row {row}: {written} is not {}",
                east_north_up[4 + row]
            );
        }
    }

    async fn tileset_of(
        state: &Arc<AppState>,
        token: &str,
        asset_id: uuid::Uuid,
    ) -> serde_json::Value {
        let (status, body) = get_with_token(
            state,
            &format!("/api/v1/assets/{asset_id}/tileset.json"),
            token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn an_ifc_map_conversion_places_and_turns_the_model() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-ifc-mapped@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "mapped.ifc",
            WALL_WITH_A_MAP_CONVERSION_IFC,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );

        let tileset = tileset_of(&state, &token, asset_id).await;
        assert_within_a_metre(
            root_translation(&tileset),
            tiletopia_core::spatial::geodetic_to_ecef(0.0, 9f64.to_radians(), 100.0),
        );
        assert_x_axis_points_north(&tileset, 0.0, 9.0);
    }

    #[tokio::test]
    async fn upload_coordinates_outrank_a_map_conversion_and_keep_its_rotation() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-ifc-mapped-upload@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "mapped.ifc",
            WALL_WITH_A_MAP_CONVERSION_IFC,
            &[("longitude", "10"), ("latitude", "20")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );

        let tileset = tileset_of(&state, &token, asset_id).await;
        assert_within_a_metre(
            root_translation(&tileset),
            tiletopia_core::spatial::geodetic_to_ecef(20f64.to_radians(), 10f64.to_radians(), 0.0),
        );
        assert_x_axis_points_north(&tileset, 20.0, 10.0);
    }

    #[tokio::test]
    async fn an_ifczip_is_unpacked_and_tiled_from_its_single_ifc() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-ifczip@example.com").await;
        let ifczip = crate::common::zip_of(&[("nested/model.ifc", WALL_ON_A_SITE_IFC.as_bytes())]);

        let (status, body) =
            upload_bytes_with_fields(&state, &token, "site.ifczip", &ifczip, &[]).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );
        assert!(
            settled.input_path.ends_with("site.ifc"),
            "{}",
            settled.input_path
        );
        let input_dir = state.data_dir.join(asset_id.to_string()).join("input");
        let inputs = std::fs::read_dir(input_dir).unwrap().count();
        assert_eq!(inputs, 1, "the input directory should hold only the .ifc");
        let asset_dir = state.data_dir.join(asset_id.to_string());
        assert!(
            tiletopia_server::element_store::store_path(&asset_dir).exists(),
            "an ifczip should build the element store"
        );

        let longitude: f64 = -(7.0 / 60.0 + 40.0 / 3600.0);
        assert_within_a_metre(
            root_translation(&tileset_of(&state, &token, asset_id).await),
            tiletopia_core::spatial::geodetic_to_ecef(
                51.5f64.to_radians(),
                longitude.to_radians(),
                12.5,
            ),
        );
    }

    #[tokio::test]
    async fn an_ifczip_without_exactly_one_ifc_is_refused() {
        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-ifczip-refused@example.com").await;
        let two_models = crate::common::zip_of(&[
            ("a.ifc", WALL_IFC.as_bytes()),
            ("b.ifc", WALL_IFC.as_bytes()),
        ]);
        let no_model = crate::common::zip_of(&[("readme.txt", b"no model".as_slice())]);

        for (ifczip, count) in [(two_models, "2"), (no_model, "0")] {
            let (status, body) = upload_bytes_with_fields(
                &state,
                &token,
                "site.ifczip",
                &ifczip,
                &[("longitude", "10"), ("latitude", "20")],
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let reason = String::from_utf8_lossy(&body);
            assert!(reason.contains(&format!("holds {count}")), "{reason}");
        }
    }

    #[tokio::test]
    async fn an_ifc_element_that_fails_to_convert_is_reported_on_the_finished_job() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-ifc-dropped@example.com").await;
        let with_a_broken_wall = WALL_IFC.replace(
            "ENDSEC;\nEND-ISO",
            "#41=IFCWALL('0003',$,'Broken',$,$,#12,#999,$);\nENDSEC;\nEND-ISO",
        );

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "wall.ifc",
            &with_a_broken_wall,
            &[("longitude", "10"), ("latitude", "20")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;

        assert_eq!(settled.status, JobStatus::Done);
        assert!(settled.tiles_written > 0, "no tiles were counted");
        let report = settled.error.expect("the job reports the dropped element");
        assert!(report.starts_with("1 IFC elements"), "{report}");
        assert!(report.contains("#41"), "{report}");
    }

    /// A mesh is tiled by this repository even with a jar configured, and lands
    /// where the upload's longitude and latitude say.
    #[tokio::test]
    async fn obj_upload_is_tiled_natively_with_a_jar_configured() {
        use tiletopia_server::db::JobStatus;

        // never run: an OBJ does not reach the external tiler any more
        let state = state_with_external_tiler(Some("/nonexistent/mago.jar".into())).await;
        let token = bootstrap_editor(&state, "native-obj-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "cube.obj",
            CUBE_OBJ,
            &[("longitude", "10"), ("latitude", "20")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );
        assert!(settled.tiles_written > 0, "no tiles were counted");

        let (status, body) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tileset.json"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tileset: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_within_a_metre(
            root_translation(&tileset),
            tiletopia_core::spatial::geodetic_to_ecef(20f64.to_radians(), 10f64.to_radians(), 0.0),
        );

        let (status, tile) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tiles/root.glb"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&tile[..4], b"glTF", "tile content is not a glb");
    }

    /// An OBJ carries no coordinates of its own, so without an upload placement
    /// the job fails saying what to send.
    #[tokio::test]
    async fn an_obj_with_no_placement_fails_naming_longitude_and_latitude() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-obj-nocoords@example.com").await;

        let (status, body) = upload_with_fields(&state, &token, "cube.obj", CUBE_OBJ, &[]).await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(settled.status, JobStatus::Failed);
        let error = settled.error.expect("a failed job says why");
        assert!(error.contains("longitude and latitude"), "{error}");
    }

    #[tokio::test]
    async fn a_dae_upload_is_tiled_natively_at_its_placement() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(Some("/nonexistent/mago.jar".into())).await;
        let token = bootstrap_editor(&state, "dae-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "quad.dae",
            ASSIMP_QUAD_DAE,
            &[("longitude", "10"), ("latitude", "20")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );
        assert!(settled.tiles_written > 0, "no tiles were counted");

        let (status, body) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tileset.json"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tileset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_within_a_metre(
            root_translation(&tileset),
            tiletopia_core::spatial::geodetic_to_ecef(20f64.to_radians(), 10f64.to_radians(), 0.0),
        );

        let (status, tile) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tiles/root.glb"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&tile[..4], b"glTF", "tile content is not a glb");
    }

    #[tokio::test]
    async fn a_dae_upload_with_no_placement_fails_naming_longitude_and_latitude() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "dae-nocoords@example.com").await;

        let (status, body) =
            upload_with_fields(&state, &token, "quad.dae", ASSIMP_QUAD_DAE, &[]).await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(settled.status, JobStatus::Failed);
        let error = settled.error.expect("a failed job says why");
        assert!(error.contains("longitude and latitude"), "{error}");
    }

    #[tokio::test]
    async fn a_malformed_dae_upload_fails_naming_collada() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "dae-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "model.dae",
            "not really collada",
            &[("longitude", "10"), ("latitude", "20")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(settled.status, JobStatus::Failed);
        let error = settled.error.expect("a failed job says why");
        assert!(error.contains("COLLADA"), "{error}");
    }

    #[tokio::test]
    async fn a_collada_1_5_upload_fails_naming_the_version() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "dae-15@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "model.dae",
            r#"<COLLADA xmlns="http://www.collada.org/2008/03/COLLADASchema" version="1.5.0"/>"#,
            &[("longitude", "10"), ("latitude", "20")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(settled.status, JobStatus::Failed);
        let error = settled.error.expect("a failed job says why");
        assert!(error.contains("1.5.0"), "{error}");
        assert!(error.contains("1.4.1"), "{error}");
    }

    /// The catch-all that used to call every unknown extension a point cloud is
    /// gone, so an extension with no tiler behind it is refused at the door.
    #[tokio::test]
    async fn an_unknown_extension_is_refused_with_the_accepted_list() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "unknown-ext-editor@example.com").await;

        let (status, body) = upload_with_fields(&state, &token, "notes.txt", "hello", &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = String::from_utf8_lossy(&body);
        assert!(message.contains("notes.txt"), "{message}");
        assert!(message.contains("glb"), "{message}");
    }

    /// mago takes longitude and latitude together or not at all, so half a
    /// placement is refused before anything is stored.
    #[tokio::test]
    async fn longitude_without_latitude_is_refused() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "half-placement-editor@example.com").await;

        let (status, body) =
            upload_with_fields(&state, &token, "cube.obj", CUBE_OBJ, &[("longitude", "10")]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = String::from_utf8_lossy(&body);
        assert!(message.contains("latitude"), "{message}");
        assert_eq!(state.db.list_assets().await.unwrap().len(), 0);
    }

    async fn served_mesh_tile(
        state: &Arc<AppState>,
        token: &str,
        fields: &[(&str, &str)],
    ) -> serde_json::Value {
        use tiletopia_server::db::JobStatus;

        let (status, body) = upload_with_fields(state, token, "cube.obj", CUBE_OBJ, fields).await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(state, asset_id).await;
        assert_eq!(
            settled.status,
            JobStatus::Done,
            "error: {:?}",
            settled.error
        );

        let (status, tile) = get_with_token(
            state,
            &format!("/api/v1/assets/{asset_id}/tiles/root.glb"),
            token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let glb = gltf::Glb::from_slice(&tile).expect("a parseable GLB");
        serde_json::from_slice(&glb.json).unwrap()
    }

    #[tokio::test]
    async fn an_upload_tiles_with_the_mesh_compression_it_names_and_meshopt_otherwise() {
        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "mesh-compression-editor@example.com").await;
        let placement = [("longitude", "10"), ("latitude", "20")];

        let unnamed = served_mesh_tile(&state, &token, &placement).await;
        assert_eq!(
            unnamed["extensionsRequired"],
            serde_json::json!(["KHR_mesh_quantization", "EXT_meshopt_compression"])
        );

        for (value, extensions) in [
            (
                "meshopt",
                &["KHR_mesh_quantization", "EXT_meshopt_compression"][..],
            ),
            ("draco", &["KHR_draco_mesh_compression"][..]),
        ] {
            let mut fields = placement.to_vec();
            fields.push(("mesh_compression", value));
            let tile = served_mesh_tile(&state, &token, &fields).await;
            assert_eq!(
                tile["extensionsRequired"],
                serde_json::json!(extensions),
                "{value}"
            );
        }

        let mut fields = placement.to_vec();
        fields.push(("mesh_compression", "none"));
        let plain = served_mesh_tile(&state, &token, &fields).await;
        assert!(plain.get("extensionsRequired").is_none());
    }

    #[tokio::test]
    async fn an_unknown_mesh_compression_is_refused_and_nothing_is_stored() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "bad-compression-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "cube.obj",
            CUBE_OBJ,
            &[("mesh_compression", "gzip")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = String::from_utf8_lossy(&body);
        assert!(message.contains("gzip"), "{message}");
        assert!(message.contains("draco"), "{message}");
        assert_eq!(state.db.list_assets().await.unwrap().len(), 0);
    }

    async fn re_tile_through_the_route(
        state: &Arc<AppState>,
        token: &str,
        asset_id: uuid::Uuid,
    ) -> tiletopia_server::db::JobRecord {
        let uri = format!("/api/v1/assets/{asset_id}/tile");
        assert_eq!(
            asset_write(state, "POST", &uri, Some(token)).await,
            StatusCode::ACCEPTED
        );
        settle_only_job(state, asset_id).await
    }

    #[tokio::test]
    async fn a_re_tile_through_the_route_keeps_the_placement_and_mesh_compression() {
        use tiletopia_core::glb_writer::MeshCompression;
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "retile-mesh-editor@example.com").await;
        let (status, body) = upload_with_fields(
            &state,
            &token,
            "cube.obj",
            CUBE_OBJ,
            &[
                ("longitude", "10"),
                ("latitude", "20"),
                ("mesh_compression", "draco"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();
        let first = settle_only_job(&state, asset_id).await;
        assert_eq!(first.status, JobStatus::Done, "{:?}", first.error);

        let re_tile = re_tile_through_the_route(&state, &token, asset_id).await;

        assert_ne!(re_tile.id, first.id);
        assert_eq!(re_tile.status, JobStatus::Done, "{:?}", re_tile.error);
        assert_eq!(re_tile.placement.longitude, Some(10.0));
        assert_eq!(re_tile.placement.latitude, Some(20.0));
        assert_eq!(re_tile.mesh_compression, MeshCompression::Draco);
        let (status, tile) = get_with_token(
            &state,
            &format!("/api/v1/assets/{asset_id}/tiles/root.glb"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let glb = gltf::Glb::from_slice(&tile).expect("a parseable GLB");
        let json: serde_json::Value = serde_json::from_slice(&glb.json).unwrap();
        assert_eq!(
            json["extensionsRequired"],
            serde_json::json!(["KHR_draco_mesh_compression"])
        );
    }

    #[tokio::test]
    async fn a_re_tile_through_the_route_keeps_the_units_of_a_dxf_upload() {
        use tiletopia_server::db::JobStatus;

        let state = test_state().await;
        let token = bootstrap_editor(&state, "retile-dxf-editor@example.com").await;
        let unitless = dxf_with_insunits("0");
        let (status, asset) = upload_dxf(&state, &token, &unitless, Some("millimetres")).await;
        assert_eq!(status, StatusCode::CREATED, "{asset}");
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();
        let first = settle_only_job(&state, asset_id).await;
        assert_eq!(first.status, JobStatus::Done, "{:?}", first.error);

        let re_tile = re_tile_through_the_route(&state, &token, asset_id).await;

        assert_ne!(re_tile.id, first.id);
        assert_eq!(re_tile.status, JobStatus::Done, "{:?}", re_tile.error);
        assert_eq!(re_tile.placement.units.as_deref(), Some("millimetres"));
    }

    #[tokio::test]
    async fn a_re_tile_after_the_data_directory_moves_reads_the_assets_current_input() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "retile-moved-editor@example.com").await;
        let (status, body) = upload_with_fields(
            &state,
            &token,
            "cube.obj",
            CUBE_OBJ,
            &[("longitude", "10"), ("latitude", "20")],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();
        let first = settle_only_job(&state, asset_id).await;
        assert_eq!(first.status, JobStatus::Done, "{:?}", first.error);
        assert_eq!(first.input_path, "input/cube.obj");

        sqlx::query("UPDATE jobs SET input_path = ?")
            .bind(format!("/moved/away/{asset_id}/input/cube.obj"))
            .execute(&state.db.pool)
            .await
            .unwrap();

        let re_tile = re_tile_through_the_route(&state, &token, asset_id).await;

        assert_eq!(re_tile.status, JobStatus::Done, "{:?}", re_tile.error);
        assert_eq!(re_tile.input_path, "input/cube.obj");
    }

    #[tokio::test]
    async fn a_native_mesh_upload_with_longitude_and_a_crs_is_refused() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "native-crs-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "cube.obj",
            CUBE_OBJ,
            &[
                ("longitude", "10"),
                ("latitude", "20"),
                ("crs", "EPSG:32632"),
            ],
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = String::from_utf8_lossy(&body);
        assert!(message.contains("cube.obj"), "{message}");
        assert!(message.contains("already places"), "{message}");
        assert!(state.db.list_assets().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_ifc_upload_with_a_crs_is_refused() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "ifc-crs-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "wall.ifc",
            WALL_IFC,
            &[("crs", "EPSG:32632")],
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = String::from_utf8_lossy(&body);
        assert!(message.contains("wall.ifc"), "{message}");
        assert!(message.contains("map conversion"), "{message}");
        assert!(state.db.list_assets().await.unwrap().is_empty());
    }

    // obj is read y up, so a vertex is easting, height and minus northing
    const UTM_DIAMOND_OBJ: &str = "\
v 499990 15 -10\nv 500010 15 -10\nv 500000 15 0\nv 500000 15 -20\n\
f 1 2 4\nf 1 3 2\n";

    const UTM_DIAMOND_Z_UP_DAE: &str = r##"<?xml version="1.0" encoding="utf-8"?>
<COLLADA xmlns="http://www.collada.org/2005/11/COLLADASchema" version="1.4.1">
  <asset><created>2026-01-01T00:00:00</created><modified>2026-01-01T00:00:00</modified><up_axis>Z_UP</up_axis></asset>
  <library_geometries>
    <geometry id="diamond"><mesh>
      <source id="p"><float_array id="p-a" count="12">499990 10 15 500010 10 15 500000 0 15 500000 20 15</float_array>
        <technique_common><accessor source="#p-a" count="4" stride="3">
          <param name="X" type="float"/><param name="Y" type="float"/><param name="Z" type="float"/>
        </accessor></technique_common></source>
      <vertices id="v"><input semantic="POSITION" source="#p"/></vertices>
      <triangles count="2"><input semantic="VERTEX" source="#v" offset="0"/><p>0 1 3 0 2 1</p></triangles>
    </mesh></geometry>
  </library_geometries>
  <library_visual_scenes><visual_scene id="s"><node><instance_geometry url="#diamond"/></node></visual_scene></library_visual_scenes>
  <scene><instance_visual_scene url="#s"/></scene>
</COLLADA>"##;

    #[tokio::test]
    async fn a_native_mesh_upload_with_a_crs_is_placed_on_that_crs() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-crs-placed@example.com").await;

        for (file_name, contents) in [
            ("diamond.obj", UTM_DIAMOND_OBJ),
            ("diamond.dae", UTM_DIAMOND_Z_UP_DAE),
        ] {
            let (status, body) = upload_with_fields(
                &state,
                &token,
                file_name,
                contents,
                &[("crs", "EPSG:32632")],
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{file_name}");
            let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

            let settled = settle_only_job(&state, asset_id).await;
            assert_eq!(
                settled.status,
                JobStatus::Done,
                "{file_name}: {:?}",
                settled.error
            );

            let (status, body) = get_with_token(
                &state,
                &format!("/api/v1/assets/{asset_id}/tileset.json"),
                &token,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let longitude = 9.0_f64.to_radians();
            let radius = tiletopia_core::spatial::WGS84_A + 15.0;
            let expected = [
                radius * longitude.cos(),
                radius * longitude.sin(),
                10.0 / 0.9996,
            ];
            let written =
                root_translation(&serde_json::from_slice::<serde_json::Value>(&body).unwrap());
            for axis in 0..3 {
                assert!(
                    (written[axis] - expected[axis]).abs() < 0.01,
                    "{file_name} axis {axis}: {written:?} is not {expected:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_native_mesh_upload_with_a_crs_that_is_not_an_epsg_code_fails_the_job() {
        use tiletopia_server::db::JobStatus;

        let state = state_with_external_tiler(None).await;
        let token = bootstrap_editor(&state, "native-crs-bad@example.com").await;

        let (status, body) =
            upload_with_fields(&state, &token, "cube.obj", CUBE_OBJ, &[("crs", "WGS84")]).await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(settled.status, JobStatus::Failed);
        let error = settled.error.expect("a failed job says why");
        assert!(error.contains("WGS84"), "{error}");
        assert!(error.contains("EPSG:32632"), "{error}");
    }

    #[tokio::test]
    async fn a_re_tile_with_no_job_tells_a_missing_input_from_an_unreadable_one() {
        let state = test_state().await;
        let token = bootstrap_admin(&state, "retile-input-admin@example.com").await;
        let asset_id = seed_asset(&state, tiletopia_server::AssetType::Model).await;
        let uri = format!("/api/v1/assets/{asset_id}/tile");
        assert_eq!(
            asset_write(&state, "POST", &uri, Some(&token)).await,
            StatusCode::NOT_FOUND
        );

        // read_dir on a file fails with NotADirectory rather than NotFound
        let asset_dir = state.data_dir.join(asset_id.to_string());
        std::fs::create_dir_all(&asset_dir).unwrap();
        std::fs::write(asset_dir.join("input"), b"").unwrap();
        assert_eq!(
            asset_write(&state, "POST", &uri, Some(&token)).await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn a_jobs_table_from_before_texture_compression_gains_it_as_none() {
        use tiletopia_core::mesh_tiler::TextureCompression;
        use tiletopia_server::db::Database;

        let dir = tempfile::tempdir().unwrap();
        let db_url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("tiletopia.db").display()
        );
        let db = Database::new(&db_url).await.unwrap();
        sqlx::query(
            "CREATE TABLE jobs (
                id TEXT PRIMARY KEY,
                asset_id TEXT NOT NULL,
                status TEXT NOT NULL,
                progress REAL DEFAULT 0.0,
                input_path TEXT NOT NULL,
                output_format TEXT NOT NULL,
                created_at TEXT NOT NULL,
                started_at TEXT,
                completed_at TEXT,
                error TEXT,
                points_processed INTEGER DEFAULT 0,
                tiles_written INTEGER DEFAULT 0,
                longitude REAL,
                latitude REAL,
                crs TEXT
            )",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (id, asset_id, status, input_path, output_format, created_at)
             VALUES (?, ?, 'done', 'cube.obj', '3dtiles', ?)",
        )
        .bind(job_id.to_string())
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(tiletopia_server::rfc3339::format(jiff::Timestamp::now()))
        .execute(&db.pool)
        .await
        .unwrap();

        db.migrate().await.unwrap();

        let job = db.get_job(job_id).await.unwrap().expect("the older row");
        assert_eq!(job.texture_compression, TextureCompression::None);
    }

    fn textured_quad_glb() -> Vec<u8> {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(70, 50, image::Rgba([200, 100, 50, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mesh = tiletopia_core::glb_writer::GlbMesh {
            positions: vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 0.0, 1.0],
                [0.0, 0.0, 1.0],
            ],
            normals: None,
            indices: Some(vec![0, 1, 2, 0, 2, 3]),
            colors: None,
            texcoords: Some(vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]),
            metadata: None,
            feature_ids: None,
            texture: Some(tiletopia_core::glb_writer::TextureData {
                image_data: png.into_inner(),
                mime_type: "image/png".to_string(),
                width: 70,
                height: 50,
            }),
            base_color_factor: None,
            node_translation: None,
            instanced_meshes: Vec::new(),
            edge_visibility: None,
        };
        let mut glb = Vec::new();
        tiletopia_core::glb_writer::write_glb(&mesh, &mut glb).unwrap();
        glb
    }

    async fn root_tile_json_and_texture(
        state: &Arc<AppState>,
        token: &str,
        asset_id: uuid::Uuid,
    ) -> (serde_json::Value, Vec<u8>) {
        let (status, tile) = get_with_token(
            state,
            &format!("/api/v1/assets/{asset_id}/tiles/root.glb"),
            token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let glb = gltf::Glb::from_slice(&tile).expect("a parseable GLB");
        let json: serde_json::Value = serde_json::from_slice(&glb.json).unwrap();
        let view = &json["bufferViews"][json["images"][0]["bufferView"].as_u64().unwrap() as usize];
        let offset = view["byteOffset"].as_u64().unwrap() as usize;
        let length = view["byteLength"].as_u64().unwrap() as usize;
        let texture = glb.bin.unwrap()[offset..offset + length].to_vec();
        (json, texture)
    }

    #[tokio::test]
    async fn a_ktx2_upload_stores_the_choice_and_tiles_basislz_etc1s_textures() {
        use tiletopia_core::mesh_tiler::TextureCompression;
        use tiletopia_server::db::JobStatus;

        let state = test_state().await;
        let token = bootstrap_editor(&state, "ktx2-editor@example.com").await;
        let (status, body) = upload_bytes_with_fields(
            &state,
            &token,
            "quad.glb",
            &textured_quad_glb(),
            &[
                ("longitude", "10"),
                ("latitude", "20"),
                ("texture_compression", "ktx2"),
                ("mesh_compression", "none"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(settled.status, JobStatus::Done, "{:?}", settled.error);
        assert_eq!(settled.texture_compression, TextureCompression::Ktx2);

        let (json, texture) = root_tile_json_and_texture(&state, &token, asset_id).await;
        assert_eq!(json["images"][0]["mimeType"], "image/ktx2");
        assert_eq!(
            json["extensionsRequired"],
            serde_json::json!(["KHR_texture_basisu"])
        );
        let reader = ktx2::Reader::new(&texture).expect("a parseable KTX2");
        let header = reader.header();
        assert_eq!((header.pixel_width, header.pixel_height), (72, 52));
        assert_eq!(
            header.supercompression_scheme,
            Some(ktx2::SupercompressionScheme::BasisLZ)
        );
    }

    #[tokio::test]
    async fn an_upload_without_texture_compression_tiles_its_source_texture() {
        use tiletopia_core::mesh_tiler::TextureCompression;
        use tiletopia_server::db::JobStatus;

        let state = test_state().await;
        let token = bootstrap_editor(&state, "ktx2-default-editor@example.com").await;
        let (status, body) = upload_bytes_with_fields(
            &state,
            &token,
            "quad.glb",
            &textured_quad_glb(),
            &[
                ("longitude", "10"),
                ("latitude", "20"),
                ("mesh_compression", "none"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

        let settled = settle_only_job(&state, asset_id).await;
        assert_eq!(settled.status, JobStatus::Done, "{:?}", settled.error);
        assert_eq!(settled.texture_compression, TextureCompression::None);

        let (json, texture) = root_tile_json_and_texture(&state, &token, asset_id).await;
        assert_eq!(json["images"][0]["mimeType"], "image/png");
        assert!(json.get("extensionsRequired").is_none());
        assert_eq!(
            image::guess_format(&texture).unwrap(),
            image::ImageFormat::Png
        );
    }

    #[tokio::test]
    async fn a_ktx2_texture_stays_readable_under_each_mesh_compression() {
        use tiletopia_server::db::JobStatus;

        let state = test_state().await;
        let token = bootstrap_editor(&state, "ktx2-mesh-editor@example.com").await;

        for (value, extensions) in [
            (
                "meshopt",
                &[
                    "KHR_texture_basisu",
                    "KHR_mesh_quantization",
                    "EXT_meshopt_compression",
                ][..],
            ),
            (
                "draco",
                &["KHR_texture_basisu", "KHR_draco_mesh_compression"][..],
            ),
        ] {
            let (status, body) = upload_bytes_with_fields(
                &state,
                &token,
                "quad.glb",
                &textured_quad_glb(),
                &[
                    ("longitude", "10"),
                    ("latitude", "20"),
                    ("texture_compression", "ktx2"),
                    ("mesh_compression", value),
                ],
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{value}");
            let asset: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let asset_id = uuid::Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();

            let settled = settle_only_job(&state, asset_id).await;
            assert_eq!(
                settled.status,
                JobStatus::Done,
                "{value}: {:?}",
                settled.error
            );

            let (json, texture) = root_tile_json_and_texture(&state, &token, asset_id).await;
            assert_eq!(
                json["extensionsRequired"],
                serde_json::json!(extensions),
                "{value}"
            );
            assert_eq!(json["images"][0]["mimeType"], "image/ktx2", "{value}");
            ktx2::Reader::new(&texture).expect("a parseable KTX2");
        }
    }

    #[tokio::test]
    async fn an_unknown_texture_compression_is_refused_naming_the_accepted_values() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "ktx2-unknown-editor@example.com").await;

        let (status, body) = upload_with_fields(
            &state,
            &token,
            "cube.obj",
            CUBE_OBJ,
            &[("texture_compression", "webp")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = String::from_utf8_lossy(&body);
        assert!(message.contains("ktx2"), "{message}");
        assert!(message.contains("none"), "{message}");
        assert_eq!(state.db.list_assets().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn ktx2_on_a_file_the_native_mesh_tiler_does_not_take_is_refused() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "ktx2-vector-editor@example.com").await;

        for filename in ["roads.geojson", "scan.las"] {
            let (status, body) = upload_with_fields(
                &state,
                &token,
                filename,
                "contents",
                &[("texture_compression", "ktx2")],
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{filename}");
            let message = String::from_utf8_lossy(&body);
            assert!(message.contains("texture_compression"), "{message}");
        }
        assert_eq!(state.db.list_assets().await.unwrap().len(), 0);
    }

    // -- asset exports --

    const EXPORT_ASSET: &str = "11111111-1111-1111-1111-111111111111";

    fn tileset_export_body() -> serde_json::Value {
        serde_json::json!({ "asset_id": EXPORT_ASSET, "format": "3dtiles_zip" })
    }

    async fn bootstrap_export_owner(state: &Arc<AppState>, email: &str) -> String {
        use tiletopia_server::{Asset, AssetStatus, AssetType};
        let (token, uid) = bootstrap_editor_with_id(state, email).await;
        state
            .db
            .create_asset(&Asset {
                id: uuid::Uuid::parse_str(EXPORT_ASSET).unwrap(),
                name: "cloud.las".into(),
                asset_type: AssetType::PointCloud,
                status: AssetStatus::Ready,
                created_at: jiff::Timestamp::now(),
                tile_count: 0,
                size_bytes: 0,
                description: String::new(),
                tags: vec![],
                owner_id: Some(uid),
                tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
            })
            .await
            .unwrap();
        token
    }

    async fn post_export(
        state: &Arc<AppState>,
        token: Option<&str>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/v1/exports")
            .header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let resp = router(Arc::clone(state))
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// A tokened GET, returning the content-disposition so download tests can
    /// assert the filename the browser will save under.
    async fn get_export(
        state: &Arc<AppState>,
        uri: &str,
        token: &str,
    ) -> (StatusCode, Option<String>, Vec<u8>) {
        let resp = router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let disposition = resp
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, disposition, bytes)
    }

    /// The whole loop the viewer drives: start a job, poll it to Ready, then
    /// pull the encoded file back down.
    #[tokio::test]
    async fn export_create_poll_and_download() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "export-editor@example.com").await;
        let (status, asset) = upload_parts(
            &state,
            Some(&token),
            &[
                ("crs", None, b"EPSG:4978".to_vec()),
                (
                    "file",
                    Some("cloud.ply"),
                    crate::common::PLY_FIXTURE.as_bytes().to_vec(),
                ),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let asset_id = asset["id"].as_str().unwrap();
        let tiled = settle_only_job(&state, uuid::Uuid::parse_str(asset_id).unwrap()).await;
        assert_eq!(
            tiled.status,
            tiletopia_server::db::JobStatus::Done,
            "{:?}",
            tiled.error
        );

        let (status, job) = post_export(
            &state,
            Some(&token),
            serde_json::json!({ "asset_id": asset_id, "format": "3dtiles_zip" }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(job["status"], "Queued");
        assert_eq!(job["format"], "Tiles3DZip");
        let id = job["id"].as_str().expect("job id").to_string();

        let settled = settled_export(&state, &id, &token).await;
        assert_eq!(settled["status"], "Ready", "job: {settled}");
        assert_eq!(
            settled["download_url"],
            format!("/api/v1/exports/download/{id}")
        );

        let (status, disposition, bytes) =
            get_export(&state, &format!("/api/v1/exports/download/{id}"), &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            disposition.as_deref(),
            Some("attachment; filename=\"tileset.zip\"")
        );
        assert_eq!(settled["file_size_bytes"], bytes.len());

        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["tiles/root.pnts", "tileset.json"]);

        for name in names {
            let mut exported = Vec::new();
            std::io::Read::read_to_end(&mut archive.by_name(&name).unwrap(), &mut exported)
                .unwrap();
            let (status, served) =
                get_with_token(&state, &format!("/api/v1/assets/{asset_id}/{name}"), &token).await;
            assert_eq!(status, StatusCode::OK, "{name}");
            if name == "tiles/root.pnts" {
                assert_eq!(exported, served);
                assert_eq!(&exported[..4], b"pnts");
            } else {
                let tileset: serde_json::Value = serde_json::from_slice(&exported).unwrap();
                assert_eq!(tileset["root"]["content"]["uri"], "tiles/root.pnts");
                let mut served: serde_json::Value = serde_json::from_slice(&served).unwrap();
                served["root"]["content"]["uri"] = "tiles/root.pnts".into();
                assert_eq!(served, tileset);
            }
        }
    }

    /// Downloading a job that has not encoded anything yet is a 404, never an
    /// empty file the caller would mistake for the export.
    #[tokio::test]
    async fn export_download_before_ready_is_not_found() {
        let state = test_state().await;
        let (token, uid) = bootstrap_editor_with_id(&state, "export-pending@example.com").await;

        let job = state
            .export_engine
            .create_export(
                uuid::Uuid::parse_str(&uid).unwrap(),
                uuid::Uuid::new_v4(),
                tiletopia_server::export::ExportFormat::Tiles3DZip,
                None,
            )
            .await;

        let (status, _, _) = get_export(
            &state,
            &format!("/api/v1/exports/download/{}", job.id),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // the job itself stays readable while it waits
        let (status, _, _) =
            get_export(&state, &format!("/api/v1/exports/{}", job.id), &token).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// Past its expiry an export is gone rather than missing, so a caller
    /// holding an old download link is told why it stopped working.
    #[tokio::test]
    async fn export_download_after_expiry_is_gone() {
        let state = test_state().await;
        let (token, uid) = bootstrap_editor_with_id(&state, "export-expired@example.com").await;
        seed_tiled_asset(&state.data_dir, EXPORT_ASSET);

        let job = state
            .export_engine
            .create_export(
                uuid::Uuid::parse_str(&uid).unwrap(),
                uuid::Uuid::parse_str(EXPORT_ASSET).unwrap(),
                tiletopia_server::export::ExportFormat::Tiles3DZip,
                None,
            )
            .await;
        state
            .export_engine
            .execute_export(job.id, &state.data_dir)
            .await
            .unwrap();
        state
            .export_engine
            .set_expires_at(
                job.id,
                jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1),
            )
            .await;

        let (status, _, body) = get_export(
            &state,
            &format!("/api/v1/exports/download/{}", job.id),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::GONE);
        let refusal: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(refusal["expired_at"].is_string(), "{refusal}");

        // and the listing says so too, rather than still offering it
        let (status, _, body) = get_export(&state, "/api/v1/exports", &token).await;
        assert_eq!(status, StatusCode::OK);
        let listing: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(listing["exports"][0]["status"], "Expired", "{listing}");
    }

    /// Stage the tiles a finished tiling job leaves, beside the upload they were
    /// built from.
    fn seed_tiled_asset(data_dir: &std::path::Path, asset_id: &str) {
        let asset_dir = data_dir.join(asset_id);
        std::fs::create_dir_all(asset_dir.join("tiles")).unwrap();
        std::fs::create_dir_all(asset_dir.join("input")).unwrap();
        std::fs::write(
            asset_dir.join("tileset.json"),
            r#"{"asset":{"version":"1.1"}}"#,
        )
        .unwrap();
        std::fs::write(asset_dir.join("tiles/0.pnts"), b"tile bytes").unwrap();
        std::fs::write(asset_dir.join("input/cloud.las"), b"the original upload").unwrap();
    }

    /// Poll a job to whatever it settles on.
    async fn settled_export(state: &Arc<AppState>, id: &str, token: &str) -> serde_json::Value {
        for _ in 0..200 {
            let (status, _, bytes) =
                get_export(state, &format!("/api/v1/exports/{id}"), token).await;
            assert_eq!(status, StatusCode::OK);
            let current: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if current["status"] != "Queued" && current["status"] != "Processing" {
                return current;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("export never settled");
    }

    /// An offline viewer export hands back one zip holding the viewer page, the
    /// tiles it reads, and the script that serves them.
    #[tokio::test]
    async fn offline_viewer_export_bundles_the_page_and_the_tiles() {
        let state = test_state().await;
        let token = bootstrap_export_owner(&state, "offline-editor@example.com").await;
        seed_tiled_asset(&state.data_dir, EXPORT_ASSET);

        let (status, job) = post_export(
            &state,
            Some(&token),
            serde_json::json!({ "asset_id": EXPORT_ASSET, "format": "offline_viewer" }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(job["format"], "OfflineViewer");
        let id = job["id"].as_str().expect("job id").to_string();

        let settled = settled_export(&state, &id, &token).await;
        assert_eq!(settled["status"], "Ready", "job: {settled}");

        let (status, disposition, bytes) =
            get_export(&state, &format!("/api/v1/exports/download/{id}"), &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            disposition.as_deref(),
            Some("attachment; filename=\"offline_viewer.zip\"")
        );

        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        for expected in [
            "index.html",
            "serve.py",
            "tiles/tileset.json",
            "tiles/tiles/0.pnts",
        ] {
            assert!(names.contains(&expected.to_string()), "{names:?}");
        }
        assert!(
            !names.iter().any(|name| name.contains("cloud.las")),
            "the upload is not part of a viewer bundle: {names:?}"
        );

        let mut html = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("index.html").unwrap(), &mut html)
            .unwrap();
        assert!(html.contains("cesiumContainer"), "{html}");
        assert!(html.contains("./tiles/tileset.json"), "{html}");
    }

    /// Exporting a viewer for an asset that was never tiled fails the job rather
    /// than handing back a page with nothing to show.
    #[tokio::test]
    async fn offline_viewer_export_of_an_untiled_asset_fails() {
        let state = test_state().await;
        let token = bootstrap_export_owner(&state, "offline-untiled@example.com").await;

        let (status, job) = post_export(
            &state,
            Some(&token),
            serde_json::json!({ "asset_id": EXPORT_ASSET, "format": "offline_viewer" }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let id = job["id"].as_str().unwrap().to_string();

        let settled = settled_export(&state, &id, &token).await;
        assert!(
            settled["status"]["Failed"]
                .as_str()
                .is_some_and(|reason| reason.contains("no tiles to view")),
            "job: {settled}"
        );

        let (status, _, _) =
            get_export(&state, &format!("/api/v1/exports/download/{id}"), &token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// The offline viewer takes the same gate as every other export kind.
    #[tokio::test]
    async fn offline_viewer_export_viewer_forbidden() {
        let state = test_state().await;
        let (token, _) = signup(&state, "offline-viewer@example.com").await;
        let (status, _) = post_export(
            &state,
            Some(&token),
            serde_json::json!({ "asset_id": EXPORT_ASSET, "format": "offline_viewer" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// The formats endpoint advertises exactly what the create endpoint takes.
    #[tokio::test]
    async fn export_formats_advertise_the_offline_viewer() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "offline-formats@example.com").await;
        let (status, _, body) = get_export(&state, "/api/v1/exports/formats", &token).await;
        assert_eq!(status, StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let offered = listed["formats"].as_array().unwrap();
        let viewer = offered
            .iter()
            .find(|f| f["id"] == "offline_viewer")
            .expect("offline_viewer offered");
        assert_eq!(viewer["extension"], ".zip");
    }

    #[tokio::test]
    async fn export_create_anonymous_rejected() {
        let state = test_state().await;
        let (status, _) = post_export(&state, None, tileset_export_body()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn export_create_viewer_forbidden() {
        let state = test_state().await;
        let (token, _) = signup(&state, "export-viewer@example.com").await;
        let (status, _) = post_export(&state, Some(&token), tileset_export_body()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_format_the_server_does_not_export_is_refused_naming_the_ones_it_does() {
        let state = test_state().await;
        let token = bootstrap_export_owner(&state, "export-format@example.com").await;
        for format in ["glb", "geojson", "png", "citygml", "dwg"] {
            let (status, refusal) = post_export(
                &state,
                Some(&token),
                serde_json::json!({ "asset_id": EXPORT_ASSET, "format": format }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{format}");
            let reason = refusal["error"].as_str().expect("a reason");
            assert!(reason.contains(format), "{reason}");
            assert!(
                reason.contains("3dtiles_zip, las, laz, terrain_bundle, obj, offline_viewer"),
                "{reason}"
            );
        }
    }

    #[tokio::test]
    async fn an_export_request_with_bounds_is_refused() {
        let state = test_state().await;
        let token = bootstrap_export_owner(&state, "export-bounds@example.com").await;
        let (status, _) = post_export(
            &state,
            Some(&token),
            serde_json::json!({
                "asset_id": EXPORT_ASSET,
                "format": "las",
                "bounds": [8.5, 47.3, 8.6, 47.4],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn an_export_is_placed_by_the_crs_field_of_the_upload() {
        let state = test_state().await;
        let token = bootstrap_editor(&state, "export-crs@example.com").await;
        let cloud = "ply\nformat ascii 1.0\nelement vertex 1\nproperty double x\n\
                     property double y\nproperty double z\nend_header\n465000 5248000 400\n";
        let (status, asset) = upload_parts(
            &state,
            Some(&token),
            &[
                ("crs", None, b"EPSG:32632".to_vec()),
                ("file", Some("cloud.ply"), cloud.as_bytes().to_vec()),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{asset}");

        let (status, job) = post_export(
            &state,
            Some(&token),
            serde_json::json!({ "asset_id": asset["id"], "format": "obj" }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let id = job["id"].as_str().unwrap();
        let settled = settled_export(&state, id, &token).await;
        assert_eq!(settled["status"], "Ready", "{settled}");
        let (_, _, bytes) =
            get_export(&state, &format!("/api/v1/exports/download/{id}"), &token).await;
        let body = String::from_utf8(bytes).unwrap();
        let vertex: Vec<f64> = body
            .lines()
            .find_map(|line| line.strip_prefix("v "))
            .unwrap()
            .split(' ')
            .map(|number| number.parse().unwrap())
            .collect();
        // cs2cs -d 10 EPSG:32632 EPSG:4326, which prints latitude first
        assert!((vertex[0] - 8.536_290_908_9).abs() < 1e-8, "{vertex:?}");
        assert!((vertex[1] - 47.384_519_152_3).abs() < 1e-8, "{vertex:?}");
        assert!((vertex[2] - 400.0).abs() < 1e-6, "{vertex:?}");
    }

    /// Another tenant's job id answers 404, so ids leak nothing.
    #[tokio::test]
    async fn export_of_another_tenant_is_invisible() {
        let state = test_state().await;
        let owner = bootstrap_export_owner(&state, "export-owner@example.com").await;
        let other = bootstrap_editor(&state, "export-other@example.com").await;

        let (status, job) = post_export(&state, Some(&owner), tileset_export_body()).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let id = job["id"].as_str().unwrap().to_string();

        let (status, _, _) = get_export(&state, &format!("/api/v1/exports/{id}"), &other).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) =
            get_export(&state, &format!("/api/v1/exports/download/{id}"), &other).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn export_listing_is_tenant_scoped() {
        let state = test_state().await;
        let owner = bootstrap_export_owner(&state, "list-owner@example.com").await;
        let other = bootstrap_editor(&state, "list-other@example.com").await;

        let (status, job) = post_export(&state, Some(&owner), tileset_export_body()).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let id = job["id"].as_str().unwrap().to_string();

        let (status, _, body) = get_export(&state, "/api/v1/exports", &owner).await;
        assert_eq!(status, StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let owner_ids: Vec<&str> = listed["exports"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["id"].as_str().unwrap())
            .collect();
        assert!(owner_ids.contains(&id.as_str()));

        let (status, _, body) = get_export(&state, "/api/v1/exports", &other).await;
        assert_eq!(status, StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(listed["exports"].as_array().unwrap().len(), 0);
    }

    // -- STAC search and COG reads --

    async fn get_json(
        state: &Arc<AppState>,
        uri: &str,
        token: &str,
    ) -> (StatusCode, serde_json::Value) {
        let (status, _, body) = get_export(state, uri, token).await;
        let value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    // TILETOPIA_STAC_API is not set anywhere in this suite, so the route sees no
    // upstream here
    #[tokio::test]
    async fn stac_search_refuses_with_no_upstream_configured() {
        let state = test_state().await;
        let (token, _) = signup(&state, "stac-search@example.com").await;
        let (status, body) = get_json(&state, "/api/v1/stac/search?limit=5", &token).await;
        // a FeatureCollection of invented items is the bug: a viewer cannot tell
        // it from a catalog's answer
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("TILETOPIA_STAC_API")
        );
        assert!(body.get("features").is_none());
    }

    #[tokio::test]
    async fn stac_search_refuses_a_malformed_bbox() {
        let state = test_state().await;
        let (token, _) = signup(&state, "stac-bbox@example.com").await;
        let (status, body) = get_json(&state, "/api/v1/stac/search?bbox=1,2,3", &token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["error"].as_str().unwrap().starts_with("bbox "));
    }

    #[tokio::test]
    async fn cog_routes_answer_an_empty_registry() {
        let state = test_state().await;
        let (token, _) = signup(&state, "cog-empty@example.com").await;

        let (status, body) = get_json(&state, "/api/v1/cog/datasets", &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["datasets"].as_array().unwrap().len(), 0);

        let (status, body) = get_json(&state, "/api/v1/cog/stats", &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["dataset_count"], 0);
        assert_eq!(body["total_size_bytes"], 0);
    }

    #[tokio::test]
    async fn cog_window_of_an_unregistered_dataset_is_a_404() {
        let state = test_state().await;
        let (token, _) = signup(&state, "cog-window@example.com").await;
        let (status, body) = get_json(
            &state,
            "/api/v1/cog/datasets/ramp/window?col=0&row=0&cols=4&rows=4",
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body["error"].as_str().unwrap().contains("ramp"));
    }
}
