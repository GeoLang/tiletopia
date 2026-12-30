#![cfg(target_os = "linux")]

#[path = "raster_ops/raw_scenes.rs"]
mod raw_scenes;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use jsonwebtoken::{EncodingKey, Header, encode};
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response, multipart};
use serde_json::{Value, json};
use terrano_core::{
    CogParams, CogReader, Compression, GeoKeyDirectory, Nodata, Raster, SampleFormat, write_cog,
};

#[path = "raster_ops/buildings.rs"]
mod buildings;
#[path = "raster_ops/scans.rs"]
mod scans;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const CELL_METRES: f64 = 10.0;
const IMAGE_COLLECTIONS: &str = "image_collections.json";
const GEOID_GRIDS: &str = "geoid_grids";
// 5 metres up for every 10 metres east
const RISE_PER_CELL: f64 = 5.0;

struct Server {
    process: Child,
    data_dir: tempfile::TempDir,
    address: String,
    srtm_url: String,
    settings: Vec<(&'static str, String)>,
    http: Client,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

fn token(subject: &str, claims: Value) -> String {
    let mut all = json!({ "sub": subject, "exp": jiff::Timestamp::now().as_second() + 3600 });
    all.as_object_mut()
        .unwrap()
        .extend(claims.as_object().unwrap().clone());
    let key = EncodingKey::from_secret(SECRET.as_bytes()).unwrap();
    encode(&Header::default(), &all, &key).unwrap()
}

fn editor(subject: &str) -> String {
    token(subject, json!({ "role": "editor" }))
}

fn wait_until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < deadline, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn body(response: Response, status: StatusCode) -> Value {
    let found = response.status();
    let text = response.text().unwrap();
    assert_eq!(found, status, "{text}");
    serde_json::from_str(&text).unwrap()
}

// an op's memory and its limit depend on the processor count
fn keep_four_processors(server_index: usize) -> std::io::Result<()> {
    let size = std::mem::size_of::<libc::cpu_set_t>();
    unsafe {
        let mut allowed: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, size, &mut allowed) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let groups_of_four = (libc::CPU_COUNT(&allowed) as usize / 4).max(1);
        let mut kept: libc::cpu_set_t = std::mem::zeroed();
        (0..libc::CPU_SETSIZE as usize)
            .filter(|processor| libc::CPU_ISSET(*processor, &allowed))
            .skip(server_index % groups_of_four * 4)
            .take(4)
            .for_each(|processor| libc::CPU_SET(processor, &mut kept));
        if libc::sched_setaffinity(0, size, &kept) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

impl Server {
    fn start() -> Server {
        Server::with_heights_from("")
    }

    fn with_heights_from(srtm_url: &str) -> Server {
        Server::with_sources(srtm_url, &json!([]))
    }

    fn with_sources(srtm_url: &str, image_collections: &Value) -> Server {
        Server::with_settings(srtm_url, image_collections, Vec::new())
    }

    fn with_settings(
        srtm_url: &str,
        image_collections: &Value,
        settings: Vec<(&'static str, String)>,
    ) -> Server {
        let data_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        std::fs::write(
            data_dir.path().join(IMAGE_COLLECTIONS),
            image_collections.to_string(),
        )
        .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let address = format!("http://127.0.0.1:{port}");
        let server = Server {
            process: Server::process(data_dir.path(), &address, srtm_url, &settings),
            data_dir,
            address,
            srtm_url: srtm_url.to_string(),
            settings,
            http: Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap(),
        };
        server.wait_for_its_answer();
        server
    }

    fn process(
        data_dir: &Path,
        address: &str,
        srtm_url: &str,
        settings: &[(&str, String)],
    ) -> Child {
        let port = address.rsplit(':').next().unwrap();
        static SERVERS_STARTED: AtomicUsize = AtomicUsize::new(0);
        let server_index = SERVERS_STARTED.fetch_add(1, Ordering::Relaxed);
        let mut command = Command::new(env!("CARGO_BIN_EXE_tiletopia"));
        // safety: sched_getaffinity and sched_setaffinity are bare syscalls on stack values
        unsafe {
            command.pre_exec(move || keep_four_processors(server_index));
        }
        command
            .args(["serve", "--host", "127.0.0.1", "--port", port])
            .arg("--data-dir")
            .arg(data_dir)
            .env("TILETOPIA_JWT_SECRET", SECRET)
            .env("TILETOPIA_ION_BASE_URL", address)
            .env("TILETOPIA_SRTM_BASE_URL", srtm_url)
            .env(
                "TILETOPIA_IMAGE_COLLECTIONS",
                data_dir.join(IMAGE_COLLECTIONS),
            )
            .env("PROJ_DATA", data_dir.join(GEOID_GRIDS))
            .env_remove("TILETOPIA_AUTH_DISABLED")
            .env_remove("TILETOPIA_MEMORY_LIMIT_MIB")
            .env_remove("TILETOPIA_BUILDINGS_MODEL")
            .env("TILETOPIA_WEBHOOK_ALLOW_PRIVATE_HOSTS", "true")
            .envs(settings.iter().map(|(name, value)| (name, value)))
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn restart(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
        self.process = Server::process(
            self.data_dir.path(),
            &self.address,
            &self.srtm_url,
            &self.settings,
        );
        self.wait_for_its_answer();
    }

    fn wait_for_its_answer(&self) {
        wait_until("the server's first answer", || {
            self.is_healthy().then_some(())
        });
    }

    fn is_healthy(&self) -> bool {
        self.http
            .get(format!("{}/api/v1/health", self.address))
            .send()
            .is_ok_and(|response| response.status() == StatusCode::OK)
    }

    fn get(&self, path: &str, bearer: &str) -> Response {
        self.http
            .get(format!("{}{path}", self.address))
            .bearer_auth(bearer)
            .send()
            .unwrap()
    }

    fn post(&self, path: &str, bearer: &str, body: &Value) -> Response {
        self.http
            .post(format!("{}{path}", self.address))
            .bearer_auth(bearer)
            .json(body)
            .send()
            .unwrap()
    }

    fn upload_dem(&self, bearer: &str, side: usize) -> String {
        self.upload(bearer, dem(side), multipart::Form::new())
    }

    fn upload(&self, bearer: &str, tiff: Vec<u8>, placement: multipart::Form) -> String {
        let form = placement
            .text("name", "dem.tif")
            .text("asset_type", "imagery")
            .part("file", multipart::Part::bytes(tiff).file_name("dem.tif"));
        let response = self
            .http
            .post(format!("{}/api/v1/assets", self.address))
            .bearer_auth(bearer)
            .multipart(form)
            .send()
            .unwrap();
        let asset = body(response, StatusCode::CREATED);
        asset["id"].as_str().unwrap().to_string()
    }

    fn run(&self, bearer: &str, asset: &str, op: Value) -> Response {
        let request = json!({ "input": { "asset": asset }, "op": op });
        self.post("/api/v1/raster-ops", bearer, &request)
    }

    fn started(&self, bearer: &str, asset: &str, op: Value) -> StartedOp {
        StartedOp::of(self.run(bearer, asset, op))
    }

    fn done(&self, bearer: &str, started: &StartedOp) {
        let job = self.ended_job(bearer, &started.job);
        assert_eq!(job["status"], "done", "{job}");
    }

    fn downloaded_raster(&self, bearer: &str, asset: &str) -> Raster {
        let answer = self.get(&format!("/api/v1/assets/{asset}/raster.tif"), bearer);
        first_band(answer.bytes().unwrap().to_vec(), self.data_dir.path())
    }

    fn summary_of_raster(&self, bearer: &str, asset: &str) -> Value {
        let path = format!("/api/v1/assets/{asset}/imagery/tilejson.json");
        body(self.get(&path, bearer), StatusCode::OK)["summary"].clone()
    }

    fn run_on_terrain(&self, bearer: &str, op: Value, region: [f64; 4]) -> Response {
        let request = json!({ "input": "terrain", "op": op, "region": region });
        self.post("/api/v1/raster-ops", bearer, &request)
    }

    fn assert_hidden_from(&self, bearer: &str, paths: &[String]) {
        for path in paths {
            let status = self.get(path, bearer).status();
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    }

    fn job(&self, bearer: &str, job: &str) -> Value {
        body(
            self.get(&format!("/api/v1/jobs/{job}"), bearer),
            StatusCode::OK,
        )
    }

    fn cancel(&self, bearer: &str, job: &str) -> StatusCode {
        self.post(&format!("/api/v1/jobs/{job}/cancel"), bearer, &json!({}))
            .status()
    }

    fn running_job(&self, bearer: &str, job: &str) -> Value {
        wait_until("the start of the job", || {
            let job = self.job(bearer, job);
            (job["status"] == "running").then_some(job)
        })
    }

    fn users_with_a_dem(&self) -> [(String, String); 2] {
        ["blocking one", "blocking two"].map(|subject| {
            let bearer = editor(subject);
            // the op with the most columns is stopped first, and those of the tests have 3000
            let dem = self.upload_dem(&bearer, 2900);
            (bearer, dem)
        })
    }

    // three raster ops run at once at most
    fn all_but_one_op_slot_taken<'a>(
        &self,
        users: &'a [(String, String); 2],
    ) -> [(&'a str, StartedOp); 2] {
        users.each_ref().map(|(bearer, dem)| {
            let op = self.started(bearer, dem, slow_op());
            self.running_job(bearer, &op.job);
            (bearer.as_str(), op)
        })
    }

    fn ended_job(&self, bearer: &str, job: &str) -> Value {
        wait_until("the end of the job", || {
            let job = self.job(bearer, job);
            let is_running = matches!(job["status"].as_str(), Some("queued" | "running"));
            (!is_running).then_some(job)
        })
    }

    fn op_processes(&self) -> Vec<PathBuf> {
        let data_dir = self.data_dir.path().to_str().unwrap();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| {
                let process = entry.unwrap().path();
                let command = std::fs::read(process.join("cmdline")).ok()?;
                let command = String::from_utf8_lossy(&command).into_owned();
                (command.contains("raster-op\0") && command.contains(data_dir)).then_some(process)
            })
            .collect()
    }

    fn stored_request(&self, asset: &str) -> PathBuf {
        self.data_dir.path().join(asset).join("input/request.json")
    }
}

struct StartedOp {
    asset: String,
    job: String,
    grid: Value,
    asset_type: Value,
}

impl StartedOp {
    fn of(answer: Response) -> StartedOp {
        let answer = body(answer, StatusCode::ACCEPTED);
        assert_eq!(answer["public"], false);
        StartedOp {
            asset: answer["id"].as_str().unwrap().to_string(),
            job: answer["job_id"].as_str().unwrap().to_string(),
            grid: answer["grid"].clone(),
            asset_type: answer["asset_type"].clone(),
        }
    }
}

fn dem(side: usize) -> Vec<u8> {
    let height = |row_and_column: (usize, usize)| row_and_column.1 as f64 * RISE_PER_CELL;
    tiff(side, CELL_METRES, height)
}

fn tiff(side: usize, cell_width: f64, height: impl Fn((usize, usize)) -> f64) -> Vec<u8> {
    let heights = (0..side * side)
        .map(|index| height((index / side, index % side)))
        .collect();
    let raster = Raster::from_vec(side, side, heights, CELL_METRES, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: 256,
        tile_height: 256,
        overview_levels: 2,
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: 400_000.0,
        origin_y: 5_200_000.0,
        pixel_width: cell_width,
        pixel_height: CELL_METRES,
        compression: Compression::Deflate,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &params, &mut bytes).unwrap();
    bytes.into_inner()
}

fn first_band(bytes: Vec<u8>, directory: &Path) -> Raster {
    let path = directory.join("download.tif");
    std::fs::write(&path, bytes).unwrap();
    let reader = CogReader::open(std::fs::File::open(&path).unwrap()).unwrap();
    let (width, height) = (reader.levels()[0].width, reader.levels()[0].height);
    let window = reader.read_window_bands(0, 0, 0, width, height).unwrap();
    window.bands()[0].clone()
}

fn slow_op() -> Value {
    json!({ "kind": "focal", "op": "median", "radius": 50 })
}

fn medium_op() -> Value {
    json!({ "kind": "focal", "op": "median", "radius": 1 })
}

#[test]
fn an_owner_gets_tiles_and_a_geotiff_and_nobody_else_does() {
    let server = Server::start();
    let (owner, stranger) = (editor("owner"), editor("stranger"));
    let dem = server.upload_dem(&owner, 400);

    let started = server.started(&owner, &dem, json!({ "kind": "slope" }));
    assert_eq!(started.grid["crs"], "EPSG:32632");
    assert_eq!(started.grid["cell_size"], CELL_METRES);
    assert_eq!(
        (&started.grid["columns"], &started.grid["rows"]),
        (&json!(400), &json!(400))
    );
    let job = server.ended_job(&owner, &started.job);
    assert_eq!(job["status"], "done", "{job}");

    let result = started.asset;
    let asset = body(
        server.get(&format!("/api/v1/assets/{result}"), &owner),
        StatusCode::OK,
    );
    assert_eq!(asset["status"], "ready");
    assert_eq!(asset["asset_type"], "imagery");
    assert_eq!(asset["tags"], json!(["raster-op"]));
    assert!(asset["size_bytes"].as_u64().unwrap() > 1000);
    let tile = format!("/api/v1/assets/{result}/imagery/10/533/360.png");
    let tilejson = format!("/api/v1/assets/{result}/imagery/tilejson.json");
    let download = format!("/api/v1/assets/{result}/raster.tif");
    let answer = server.get(&tile, &owner);
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(answer.headers()["content-type"], "image/png");
    let elsewhere = format!("/api/v1/assets/{result}/imagery/10/100/360.png");
    let blank = server.get(&elsewhere, &owner).bytes().unwrap();
    assert_ne!(answer.bytes().unwrap(), blank);
    let answer = server.get(&download, &owner);
    assert_eq!(answer.headers()["content-type"], "image/tiff");
    let slope = first_band(answer.bytes().unwrap().to_vec(), server.data_dir.path());
    let expected = (RISE_PER_CELL / CELL_METRES).atan().to_degrees();
    assert!((slope.get(200, 200).unwrap() - expected).abs() < 1e-3);

    let refused = server.run(&stranger, &dem, json!({ "kind": "slope" }));
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let private_paths = [
        &tile,
        &tilejson,
        &download,
        &format!("/api/v1/assets/{dem}/raster.tif"),
        &format!("/api/v1/jobs/{}", started.job),
    ];
    for path in private_paths {
        assert_eq!(
            server.get(path, &stranger).status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    let key = asset["tile_key"].as_str().unwrap();
    let anonymous = |path: &str| {
        let url = format!("{}{path}?tile_key={key}", server.address);
        server.http.get(url).send().unwrap().status()
    };
    assert_eq!(anonymous(&tile), StatusCode::OK);
    assert_eq!(anonymous(&download), StatusCode::UNAUTHORIZED);
    assert_eq!(anonymous("/api/v1/raster-ops"), StatusCode::UNAUTHORIZED);
}

#[test]
fn a_surface_from_points_is_private_and_an_input_for_the_raster_ops() {
    let server = Server::start();
    let (owner, stranger) = (editor("owner"), editor("stranger"));
    // 10 more for every 0.001 degrees to the east
    let points: Vec<[f64; 3]> = (0..60)
        .map(|index| [index * 37 % 60, index * 23 % 59])
        .map(|[east, north]| {
            let (east, north) = (east as f64 / 1000.0, north as f64 / 1000.0);
            [9.0 + east, 47.0 + north, 100.0 + 10_000.0 * east]
        })
        .collect();
    let request = json!({ "points": points, "method": "kriging", "name": "Lead" });
    let viewer = token("owner", json!({ "role": "viewer" }));
    let refused = server.post("/api/v1/surfaces", &viewer, &request);
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let started = StartedOp::of(server.post("/api/v1/surfaces", &owner, &request));
    assert_eq!(started.grid["crs"], "EPSG:32632");
    server.done(&owner, &started);
    let surface = started.asset;
    let summary = server.summary_of_raster(&owner, &surface);
    let band = &summary["bands"][0];
    assert!(
        (band["lowest"].as_f64().unwrap() - 100.0).abs() < 15.0,
        "{band}"
    );
    assert!(
        (band["highest"].as_f64().unwrap() - 690.0).abs() < 15.0,
        "{band}"
    );
    assert_eq!(summary["surface"]["points"], 60);
    assert_eq!(summary["surface"]["leave_one_out"]["points"], 60);
    assert!(
        summary["surface"]["variogram"]["lags"]
            .as_array()
            .unwrap()
            .len()
            > 3
    );
    let raster = server.downloaded_raster(&owner, &surface);
    let columns = started.grid["columns"].as_u64().unwrap() as usize;
    assert_eq!(raster.width(), columns);
    let middle = raster.get(raster.height() / 2, columns / 2).unwrap();
    assert!((middle - 395.0).abs() < 15.0, "{middle}");

    server.assert_hidden_from(
        &stranger,
        &[
            format!("/api/v1/assets/{surface}/raster.tif"),
            format!("/api/v1/assets/{surface}/imagery/tilejson.json"),
            format!("/api/v1/jobs/{}", started.job),
        ],
    );
    let refused = server.run(&stranger, &surface, json!({ "kind": "slope" }));
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let slope = server.started(&owner, &surface, json!({ "kind": "slope" }));
    server.done(&owner, &slope);
    // 10 up in 76 metres
    let slope = server.downloaded_raster(&owner, &slope.asset);
    let middle = slope.get(slope.height() / 2, slope.width() / 2).unwrap();
    assert!((middle - 7.5).abs() < 3.0, "{middle}");
}

#[test]
fn a_viewer_and_a_token_without_the_raster_ops_scope_cannot_run_an_op() {
    let server = Server::start();
    let owner = editor("owner");
    let dem = server.upload_dem(&owner, 64);
    let tool = |scope: &str| {
        let scopes = ["tiletopia:read", scope];
        token("owner", json!({ "token_use": "tool", "scope": scopes }))
    };
    let slope = json!({ "kind": "slope" });
    for refused in [
        token("owner", json!({ "role": "viewer" })),
        tool("tiletopia:write"),
    ] {
        let answer = server.run(&refused, &dem, slope.clone());
        assert_eq!(answer.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            server.get("/api/v1/raster-ops", &refused).status(),
            StatusCode::OK
        );
    }
    let of_the_chat = tool("tiletopia:raster-ops");
    let started = server.started(&of_the_chat, &dem, slope);
    assert_eq!(
        server.ended_job(&of_the_chat, &started.job)["status"],
        "done"
    );
    let delete = server
        .http
        .delete(format!("{}/api/v1/assets/{dem}", server.address))
        .bearer_auth(&of_the_chat);
    assert_eq!(delete.send().unwrap().status(), StatusCode::FORBIDDEN);

    let answer = server.run(
        &owner,
        &dem,
        json!({ "kind": "color_relief", "color_file": "/etc/passwd" }),
    );
    let refused = body(answer, StatusCode::BAD_REQUEST);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .starts_with("no op is named")
    );
}

#[test]
fn a_cancelled_op_leaves_no_process() {
    let server = Server::start();
    let owner = editor("owner");
    let dem = server.upload_dem(&owner, 1500);
    let started = server.started(&owner, &dem, slow_op());
    let processes = wait_until("the op's process", || {
        let processes = server.op_processes();
        (!processes.is_empty()).then_some(processes)
    });
    assert_eq!(processes.len(), 1);
    let environment = std::fs::read(processes[0].join("environ")).unwrap();
    assert!(!String::from_utf8_lossy(&environment).contains(SECRET));

    assert_eq!(server.cancel(&owner, &started.job), StatusCode::ACCEPTED);
    assert_eq!(
        server.ended_job(&owner, &started.job)["status"],
        "cancelled"
    );
    assert_eq!(server.op_processes(), Vec::<PathBuf>::new());
}

fn webhook_receiver() -> (String, mpsc::Receiver<Value>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let mut request = BufReader::new(connection.unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                if line.trim().is_empty() {
                    break;
                }
            }
            let mut content = vec![0; length];
            request.read_exact(&mut content).unwrap();
            let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            request.get_mut().write_all(answer).unwrap();
            if sender
                .send(serde_json::from_slice(&content).unwrap())
                .is_err()
            {
                break;
            }
        }
    });
    (url, receiver)
}

fn time_of(job: &Value, field: &str) -> jiff::Timestamp {
    job[field].as_str().unwrap().parse().unwrap()
}

#[test]
fn an_op_gives_way_to_another_user_once_and_ends_later() {
    let server = Server::start();
    let (first, second) = (editor("first"), editor("second"));
    let (url, events) = webhook_receiver();
    let subscription =
        json!({ "url": url, "events": ["job.completed", "job.failed", "job.cancelled"] });
    let created = server.post("/api/v1/webhooks", &first, &subscription);
    assert_eq!(created.status(), StatusCode::CREATED);
    let dem = server.upload_dem(&first, 3000);
    let long_dem = server.upload_dem(&second, 1500);
    let users = server.users_with_a_dem();
    let blocking = server.all_but_one_op_slot_taken(&users);

    let long = server.started(&first, &dem, medium_op());
    server.running_job(&first, &long.job);
    let queued_behind = server.started(&first, &dem, json!({ "kind": "slope" }));
    let other = server.started(&second, &long_dem, slow_op());
    server.running_job(&second, &other.job);
    let gave_way = server.job(&first, &long.job);
    assert_eq!(gave_way["status"], "queued", "{gave_way}");
    assert_eq!(gave_way["progress"], 0.0);
    assert!(gave_way["error"].is_null() && gave_way["started_at"].is_null());
    assert_eq!(server.job(&first, &queued_behind.job)["status"], "queued");
    let files = std::fs::read_dir(server.data_dir.path().join(&long.asset)).unwrap();
    let names: Vec<_> = files.map(|file| file.unwrap().file_name()).collect();
    assert_eq!(names, ["input"]);
    // a job is running a moment before its process is
    wait_until("three processes", || {
        (server.op_processes().len() == 3).then_some(())
    });
    for (bearer, op) in &blocking {
        assert_eq!(server.job(bearer, &op.job)["status"], "running");
    }

    assert_eq!(server.cancel(&second, &other.job), StatusCode::ACCEPTED);
    server.running_job(&first, &long.job);
    // the op that gave way has the most columns again, and one of the others is stopped now
    let small_dem = server.upload_dem(&second, 64);
    let small = server.started(&second, &small_dem, json!({ "kind": "slope" }));
    let small_end = server.ended_job(&second, &small.job);
    assert_eq!(small_end["status"], "done", "{small_end}");
    let long_end = server.ended_job(&first, &long.job);
    assert_eq!(long_end["status"], "done", "{long_end}");
    assert!(time_of(&long_end, "started_at") < time_of(&small_end, "started_at"));
    for (bearer, op) in &blocking {
        server.cancel(bearer, &op.job);
    }
    let behind_end = server.ended_job(&first, &queued_behind.job);
    assert_eq!(behind_end["status"], "done", "{behind_end}");

    for job in [&long.job, &queued_behind.job] {
        let event = events.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(event["event"], "job.completed", "{event}");
        assert_eq!(event["data"]["job_id"], **job);
    }
}

#[test]
fn a_cancel_or_a_delete_of_an_op_that_gives_way_ends_it() {
    let server = Server::start();
    let (first, second) = (editor("first"), editor("second"));
    let dem = server.upload_dem(&first, 3000);
    let users = server.users_with_a_dem();
    let small_dem = server.upload_dem(&second, 64);
    let slope = || json!({ "kind": "slope" });
    for pause in [0, 5, 20, 60, 200] {
        let blocking = server.all_but_one_op_slot_taken(&users);
        let long = server.started(&first, &dem, slow_op());
        server.running_job(&first, &long.job);
        let other = server.started(&second, &small_dem, slope());
        std::thread::sleep(Duration::from_millis(pause));
        assert!(server.cancel(&first, &long.job).is_success());
        assert_eq!(server.ended_job(&first, &long.job)["status"], "cancelled");
        assert_eq!(server.ended_job(&second, &other.job)["status"], "done");

        let long = server.started(&first, &dem, slow_op());
        server.running_job(&first, &long.job);
        let other = server.started(&second, &small_dem, slope());
        std::thread::sleep(Duration::from_millis(pause));
        let deleted = server
            .http
            .delete(format!("{}/api/v1/assets/{}", server.address, long.asset))
            .bearer_auth(&first)
            .send()
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        assert_eq!(server.ended_job(&second, &other.job)["status"], "done");
        let directory = server.data_dir.path().join(&long.asset);
        wait_until("the end of the deleted op", || {
            (!directory.exists()).then_some(())
        });
        for (bearer, op) in &blocking {
            server.cancel(bearer, &op.job);
        }
        wait_until("the end of every op", || {
            server.op_processes().is_empty().then_some(())
        });
    }
}

#[test]
fn an_op_over_its_memory_fails_and_the_server_answers() {
    let server = Server::start();
    let owner = editor("owner");
    let dem = server.upload_dem(&owner, 1500);
    let blocking = [(); 3].map(|()| server.started(&owner, &dem, slow_op()));
    let waiting = server.started(&owner, &dem, json!({ "kind": "slope" }));
    // an op that does not fit is refused before it is queued, so the test changes the stored request
    let request_file = server.stored_request(&waiting.asset);
    let mut request: Value =
        serde_json::from_slice(&std::fs::read(&request_file).unwrap()).unwrap();
    request["work"]["Op"]["request"]["cell_size_metres"] = json!(1.0);
    request["memory_bytes"] = json!(0);
    std::fs::write(&request_file, request.to_string()).unwrap();
    for op in &blocking {
        assert!(server.cancel(&owner, &op.job).is_success());
    }

    let job = server.ended_job(&owner, &waiting.job);
    assert_eq!(job["status"], "failed", "{job}");
    assert!(
        job["error"]
            .as_str()
            .unwrap()
            .contains("needed more than its"),
        "{job}"
    );
    assert!(server.is_healthy());
    let next = server.started(&owner, &dem, json!({ "kind": "tpi" }));
    assert_eq!(server.ended_job(&owner, &next.job)["status"], "done");
}

#[test]
fn an_op_that_does_not_fit_and_an_eleventh_waiting_op_are_refused() {
    let server = Server::start();
    let owner = editor("owner");
    let dem = server.upload_dem(&owner, 1500);
    let slope_at = |cell_size: f64| {
        let request = json!({
            "input": { "asset": dem }, "op": { "kind": "slope" }, "cell_size": cell_size,
        });
        server.post("/api/v1/raster-ops", &owner, &request)
    };
    // one GeoTIFF has at most 16384 x 16384 cells
    let refused = body(slope_at(0.5), StatusCode::BAD_REQUEST);
    let finest = refused["finest_cell_size"].as_f64().unwrap();
    assert!((0.9..10.0).contains(&finest), "{refused}");

    for _ in 0..3 {
        server.started(&owner, &dem, slow_op());
    }
    wait_until("three ops at once", || {
        (server.op_processes().len() == 3).then_some(())
    });
    for _ in 0..10 {
        assert_eq!(slope_at(finest).status(), StatusCode::ACCEPTED);
    }
    let refused = body(slope_at(finest), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        refused["error"].as_str().unwrap().contains("waiting"),
        "{refused}"
    );
    let other = editor("other");
    let other_dem = server.upload_dem(&other, 64);
    server.started(&other, &other_dem, json!({ "kind": "slope" }));
}

#[test]
fn neighbour_ops_on_cells_that_are_not_square_read_the_uploaded_cells() {
    const CELL_WIDTH: f64 = 15.0;
    const RISE_EAST: f64 = 0.3;
    const RISE_SOUTH: f64 = 0.2;
    const SIDE: usize = 300;
    let server = Server::start();
    let owner = editor("owner");
    let plane = || {
        tiff(SIDE, CELL_WIDTH, |(row, column)| {
            column as f64 * CELL_WIDTH * RISE_EAST + row as f64 * CELL_METRES * RISE_SOUTH
        })
    };
    let result_of = |asset: &str, op: Value| {
        let started = server.started(&owner, asset, op);
        server.done(&owner, &started);
        server.downloaded_raster(&owner, &started.asset)
    };

    let dem = server.upload(&owner, plane(), multipart::Form::new());
    let slope = result_of(&dem, json!({ "kind": "slope" }));
    let expected = RISE_EAST.hypot(RISE_SOUTH).atan().to_degrees();
    for row in 20..slope.height() - 20 {
        for column in 20..slope.width() - 20 {
            let found = slope.get(row, column).unwrap();
            assert!((found - expected).abs() < 1e-3, "{row} {column}: {found}");
        }
    }
    let classes = json!([{ "min": 0.0, "max": 1e9, "value": 7.0 }]);
    let classified = result_of(&dem, json!({ "kind": "reclassify", "classes": classes }));
    assert_eq!(classified.get(100, 100), Some(7.0));

    let (west, north) = (400_000.0, 5_200_000.0);
    let east = west + SIDE as f64 * CELL_WIDTH;
    let south = north - SIDE as f64 * CELL_METRES;
    let placement = multipart::Form::new()
        .text("bounds", format!("{west},{south},{east},{north}"))
        .text("crs", "EPSG:32632");
    let placed_by_the_form = server.upload(&owner, plane(), placement);
    for kind in [
        "slope",
        "aspect",
        "hillshade",
        "tri",
        "tpi",
        "roughness",
        "focal",
    ] {
        let answer = server.run(&owner, &placed_by_the_form, json!({ "kind": kind }));
        let refused = body(answer, StatusCode::BAD_REQUEST);
        let advice = "gdal_translate -a_srs EPSG:32632 -a_ullr 400000 5200000 404500 5197000";
        assert!(
            refused["error"].as_str().unwrap().contains(advice),
            "{refused}"
        );
    }
    let doubled = json!({ "kind": "bandmath", "expr": "b0 * 2" });
    server.started(&owner, &placed_by_the_form, doubled);
}

#[test]
fn a_killed_server_leaves_no_op_process() {
    let mut server = Server::start();
    let owner = editor("owner");
    let dem = server.upload_dem(&owner, 1500);
    server.started(&owner, &dem, slow_op());
    wait_until("the op's process", || {
        (!server.op_processes().is_empty()).then_some(())
    });
    server.process.kill().unwrap();
    server.process.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !server.op_processes().is_empty() {
        assert!(Instant::now() < deadline, "the op outlived its server");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_op_of_more_than_its_time_is_refused_before_it_is_queued() {
    let server = Server::start();
    let owner = editor("owner");
    let dem = server.upload_dem(&owner, 1500);
    let request = json!({
        "input": { "asset": dem },
        "op": { "kind": "bandmath", "expr": vec!["b0"; 160].join("+") },
        "cell_size": 1.3,
    });
    let answer = server.post("/api/v1/raster-ops", &owner, &request);
    let refused = body(answer, StatusCode::BAD_REQUEST);
    let reason = refused["error"].as_str().unwrap();
    assert!(reason.contains("and 1 minute is the most."), "{refused}");
    assert!(refused["finest_cell_size"].is_number());
}

#[test]
fn a_region_op_gives_classes_with_their_areas() {
    const SIDE: usize = 300;
    let server = Server::start();
    let owner = editor("owner");
    // two slopes that meet in the middle column, which falls to the south
    let valley = tiff(SIDE, CELL_METRES, |(row, column)| {
        column.abs_diff(SIDE / 2) as f64 * 4.0 + (SIDE - row) as f64
    });
    let dem = server.upload(&owner, valley, multipart::Form::new());
    let started = server.started(
        &owner,
        &dem,
        json!({ "kind": "stream_order", "threshold": 200_000 }),
    );
    assert_eq!(started.asset_type, "imagery");
    server.done(&owner, &started);

    let streams = server.downloaded_raster(&owner, &started.asset);
    let count = |cells: &mut dyn Iterator<Item = (usize, usize)>| {
        cells
            .filter(|(row, column)| streams.get(*row, *column).is_some_and(|order| order >= 1.0))
            .count()
    };
    let middle = SIDE / 2;
    assert!(count(&mut (100..SIDE - 5).map(|row| (row, middle))) > 150);
    assert_eq!(count(&mut (100..200).map(|row| (row, middle + 60))), 0);

    let summary = server.summary_of_raster(&owner, &started.asset);
    assert_eq!(summary["kind"], "classes", "{summary}");
    let cells = streams.data().iter().filter(|order| **order == 1.0).count();
    let areas = summary["areas"].as_array().unwrap();
    let first_order = areas.iter().find(|area| area["value"] == 1.0).unwrap();
    assert_eq!(
        first_order["square_metres"],
        cells as f64 * CELL_METRES * CELL_METRES
    );
    let upload = body(
        server.get(
            &format!("/api/v1/assets/{dem}/imagery/tilejson.json"),
            &owner,
        ),
        StatusCode::OK,
    );
    assert!(upload.get("summary").is_none());
}

#[test]
fn ground_hidden_behind_a_wall_is_transparent_and_named() {
    const SIDE: usize = 600;
    let server = Server::start();
    let owner = editor("owner");
    let wall = tiff(SIDE, CELL_METRES, |(_, column)| match column {
        200 => 500.0,
        _ => 0.0,
    });
    let dem = server.upload(&owner, wall, multipart::Form::new());
    let tilejson = body(
        server.get(
            &format!("/api/v1/assets/{dem}/imagery/tilejson.json"),
            &owner,
        ),
        StatusCode::OK,
    );
    let [west, south, east, north] = [0, 1, 2, 3].map(|i| tilejson["bounds"][i].as_f64().unwrap());
    let latitude = (south + north) / 2.0;
    let longitude = |part: f64| west + part * (east - west);
    let started = server.started(
        &owner,
        &dem,
        json!({ "kind": "viewshed", "observer": [longitude(0.1), latitude], "radius": 20_000 }),
    );
    server.done(&owner, &started);

    let summary = server.summary_of_raster(&owner, &started.asset);
    let areas = summary["areas"].as_array().unwrap();
    let names: Vec<_> = areas
        .iter()
        .map(|area| (&area["value"], &area["name"]))
        .collect();
    assert_eq!(
        names,
        [
            (&json!(0.0), &json!("hidden")),
            (&json!(1.0), &json!("visible"))
        ]
    );
    let tile = |longitude: f64| {
        const ZOOM: u32 = 15;
        let tiles = f64::from(1 << ZOOM);
        let column = (longitude + 180.0) / 360.0 * tiles;
        let row = (1.0 - latitude.to_radians().tan().asinh() / std::f64::consts::PI) / 2.0 * tiles;
        let path = format!(
            "/api/v1/assets/{}/imagery/{ZOOM}/{}/{}.png",
            started.asset, column as u32, row as u32
        );
        server.get(&path, &owner).bytes().unwrap()
    };
    let blank = tile(longitude(-10.0));
    assert_eq!(tile(longitude(0.8)), blank);
    assert_ne!(tile(longitude(0.1)), blank);
}

#[test]
fn an_op_on_classes_reads_no_averaged_code() {
    let server = Server::start();
    let owner = editor("owner");
    // the overview has the average of 3, 8, 8 and 8, which is no code of the raster
    let code = |(row, column): (usize, usize)| match (row % 2, column % 2) {
        (0, 0) => 3.0,
        _ => 8.0,
    };
    for cell_width in [CELL_METRES, 1.5 * CELL_METRES] {
        let raster = tiff(1200, cell_width, code);
        let classes = server.upload(&owner, raster, multipart::Form::new());
        let request = json!({
            "input": { "asset": classes },
            "op": { "kind": "sieve", "threshold": 2 },
            "cell_size": 40.0,
        });
        let started = StartedOp::of(server.post("/api/v1/raster-ops", &owner, &request));
        server.done(&owner, &started);
        let summary = server.summary_of_raster(&owner, &started.asset);
        assert_eq!(summary["kind"], "classes");
        for area in summary["areas"].as_array().unwrap() {
            assert!(
                [3.0, 8.0].contains(&area["value"].as_f64().unwrap()),
                "{summary}"
            );
        }
    }
}

#[test]
fn features_are_a_private_document_with_a_summary() {
    let server = Server::start();
    let (owner, stranger) = (editor("owner"), editor("stranger"));
    let dem = server.upload_dem(&owner, 200);
    let started = server.started(&owner, &dem, json!({ "kind": "contours", "interval": 100 }));
    assert_eq!(started.asset_type, "geojson");
    server.done(&owner, &started);

    let result = &started.asset;
    let asset = body(
        server.get(&format!("/api/v1/assets/{result}"), &owner),
        StatusCode::OK,
    );
    assert_eq!(
        (&asset["asset_type"], &asset["status"], &asset["public"]),
        (&json!("geojson"), &json!("ready"), &json!(false))
    );
    let document = format!("/api/v1/assets/{result}/documents/doc.geojson");
    let summary = format!("/api/v1/assets/{result}/documents/summary.json");
    let answer = server.get(&document, &owner);
    assert_eq!(answer.headers()["content-type"], "application/geo+json");
    let contours = body(answer, StatusCode::OK);
    let features = contours["features"].as_array().unwrap();
    // the ground climbs from 0 to 995 metres
    assert!((9..=10).contains(&features.len()), "{}", features.len());
    let summary_answer = body(server.get(&summary, &owner), StatusCode::OK);
    assert_eq!(summary_answer["kind"], "features");
    assert_eq!(summary_answer["count"], features.len());
    let metres = summary_answer["length_metres"].as_f64().unwrap();
    let expected = features.len() as f64 * 2000.0;
    assert!((metres - expected).abs() < 0.02 * expected, "{metres}");

    server.assert_hidden_from(&stranger, &[document.clone(), summary.clone()]);
    let key = asset["tile_key"].as_str().unwrap();
    for path in [&document, &summary] {
        let anonymous = |query: &str| {
            let url = format!("{}{path}{query}", server.address);
            server.http.get(url).send().unwrap().status()
        };
        assert_eq!(anonymous(&format!("?tile_key={key}")), StatusCode::OK);
        assert_eq!(anonymous(""), StatusCode::NOT_FOUND);
    }
    let raster = server.get(&format!("/api/v1/assets/{result}/raster.tif"), &owner);
    assert_eq!(raster.status(), StatusCode::NOT_FOUND);
}

const TERRAIN_SAMPLES: usize = 601;

// the height at a sample of a one-degree cell, counted from its south west corner
fn terrain_height(row: usize, column: usize) -> f32 {
    (row * 3 + column * 2) as f32 + ((row * column) % 17) as f32
}

fn stage_terrain(server: &Server, south: i32, west: i32) {
    let directory = server.data_dir.path().join("dem");
    std::fs::create_dir_all(&directory).unwrap();
    let heights: Vec<u8> = (0..TERRAIN_SAMPLES * TERRAIN_SAMPLES)
        .map(|index| terrain_height(index / TERRAIN_SAMPLES, index % TERRAIN_SAMPLES))
        .flat_map(f32::to_le_bytes)
        .collect();
    std::fs::write(directory.join(format!("{south}_{west}.bin")), heights).unwrap();
}

fn assert_heights_of_a_click(server: &Server, bearer: &str, started: &StartedOp, region: [f64; 4]) {
    let heights = server.downloaded_raster(bearer, &started.asset);
    let cell = started.grid["cell_size"].as_f64().unwrap();
    for (row, column) in [(0, 0), (37, 91), (100, 100), (150, 20)] {
        let longitude = region[0] + (column as f64 + 0.5) * cell;
        let latitude = region[3] - (row as f64 + 0.5) * cell;
        let click = format!("/api/v1/elevation/point?lat={latitude}&lon={longitude}");
        let click = body(server.get(&click, bearer), StatusCode::OK);
        let (found, expected) = (
            heights.get(row, column).unwrap(),
            click["elevation_m"].as_f64().unwrap(),
        );
        assert!((found - expected).abs() < 2e-3, "{found} {expected}");
    }
}

#[test]
fn users_run_ops_on_the_heights_that_a_click_shows() {
    let server = Server::start();
    let users = [editor("first"), editor("second")];
    stage_terrain(&server, 46, 7);
    let region = [7.25, 46.5, 7.35, 46.6];
    let same_heights = json!({ "kind": "bandmath", "expr": "b0" });
    let started = users
        .each_ref()
        .map(|bearer| StartedOp::of(server.run_on_terrain(bearer, same_heights.clone(), region)));
    for (bearer, started) in users.iter().zip(&started) {
        assert_eq!(started.grid["crs"], "EPSG:4326");
        server.done(bearer, started);
        assert_heights_of_a_click(&server, bearer, started, region);
    }
    for (bearer, of_the_other) in users.iter().rev().zip(&started) {
        let result = &of_the_other.asset;
        let paths = [
            "raster.tif",
            "imagery/tilejson.json",
            "imagery/10/532/361.png",
        ];
        let paths = paths.map(|path| format!("/api/v1/assets/{result}/{path}"));
        server.assert_hidden_from(bearer, &paths);
        let again = server.run(bearer, result, json!({ "kind": "slope" }));
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
    }

    let owner = &users[0];
    let slope = json!({ "kind": "slope" });
    let on_the_ground = StartedOp::of(server.run_on_terrain(owner, slope.clone(), region));
    assert_eq!(on_the_ground.grid["crs"], "EPSG:32632");
    server.done(owner, &on_the_ground);
    let summary = server.summary_of_raster(owner, &on_the_ground.asset);
    assert_eq!(summary["kind"], "values");

    // the last column is compared with one of the next degree cell
    stage_terrain(&server, 46, 8);
    let up_to_the_next_cell = [7.95, 46.5, 8.0, 46.55];
    let position = json!({ "kind": "tpi" });
    let answer = server.run_on_terrain(owner, position, up_to_the_next_cell);
    let at_the_edge = StartedOp::of(answer);
    server.done(owner, &at_the_edge);
    let position = server.downloaded_raster(owner, &at_the_edge.asset);
    let last_column = position.width() - 1;
    assert!(position.get(90, last_column).is_some_and(f64::is_finite));

    let without_region = json!({ "input": "terrain", "op": slope });
    let in_feet = json!({
        "input": "terrain", "op": slope, "region": region, "metres_per_height_unit": 0.3048,
    });
    let classes = json!({ "input": "terrain", "op": { "kind": "polygonize" }, "region": region });
    let not_staged = json!({ "input": "terrain", "op": slope, "region": [2.1, 48.1, 2.2, 48.2] });
    for (request, reason) in [
        (without_region, "set region"),
        (in_feet, "leave metres_per_height_unit out"),
        (classes, "reads a raster of classes"),
        (not_staged, "no elevation data staged"),
    ] {
        let answer = server.post("/api/v1/raster-ops", owner, &request);
        let refused = body(answer, StatusCode::BAD_REQUEST);
        assert!(
            refused["error"].as_str().unwrap().contains(reason),
            "{refused}"
        );
    }
}

#[test]
fn the_ground_below_a_water_level_is_measured() {
    let server = Server::start();
    let owner = editor("owner");
    stage_terrain(&server, 46, 7);
    let region = [7.25, 46.5, 7.35, 46.6];
    let below = |metres: f64| {
        let classes = json!([{ "min": -12000, "max": metres, "value": 1 }]);
        json!({ "kind": "reclassify", "classes": classes })
    };
    let heights = json!({ "kind": "bandmath", "expr": "b0" });
    let heights = StartedOp::of(server.run_on_terrain(&owner, heights, region));
    server.done(&owner, &heights);
    let mut heights = server
        .downloaded_raster(&owner, &heights.asset)
        .data()
        .to_vec();
    heights.sort_by(f64::total_cmp);
    let middle = (heights[heights.len() / 2 - 1] + heights[heights.len() / 2]) / 2.0;

    let [half, nothing] = [middle, heights[0] - 1.0].map(|level| {
        let started = StartedOp::of(server.run_on_terrain(&owner, below(level), region));
        server.done(&owner, &started);
        server.summary_of_raster(&owner, &started.asset)
    });
    assert_eq!(half["areas"][0]["value"], 1.0, "{half}");
    let flooded = half["areas"][0]["square_metres"].as_f64().unwrap();
    // 0.1 degrees of longitude and latitude at 46.55 degrees north
    let region_square_metres = 7_673.0 * 11_117.0;
    assert!(
        (flooded / region_square_metres - 0.5).abs() < 0.01,
        "{flooded}"
    );
    assert_eq!(nothing["kind"], "classes");
    assert_eq!(nothing["areas"], json!([]));
}

#[derive(Clone, Copy, PartialEq)]
enum Bucket {
    Missing,
    Stalled,
    Working,
}

struct SrtmBucket {
    url: String,
    state: Arc<Mutex<Bucket>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl SrtmBucket {
    fn start() -> SrtmBucket {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bucket = SrtmBucket {
            url: format!("http://{}", listener.local_addr().unwrap()),
            state: Arc::new(Mutex::new(Bucket::Missing)),
            requests: Arc::default(),
        };
        let (state, requests) = (Arc::clone(&bucket.state), Arc::clone(&bucket.requests));
        std::thread::spawn(move || {
            let mut stalled = Vec::new();
            for connection in listener.incoming() {
                let mut request = BufReader::new(connection.unwrap());
                let mut first_line = String::new();
                request.read_line(&mut first_line).unwrap();
                requests.lock().unwrap().push(first_line);
                let content = match *state.lock().unwrap() {
                    Bucket::Stalled => {
                        stalled.push(request);
                        continue;
                    }
                    Bucket::Missing => None,
                    Bucket::Working => Some(gzipped_tile()),
                };
                let status = if content.is_some() {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let content = content.unwrap_or_default();
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    content.len()
                );
                let mut line = String::new();
                while request.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                // a server that is killed has closed the connection
                let _ = request.get_mut().write_all(head.as_bytes());
                let _ = request.get_mut().write_all(&content);
            }
        });
        bucket
    }

    fn becomes(&self, state: Bucket) {
        *self.state.lock().unwrap() = state;
    }

    fn requests(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn gzipped_tile() -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    for index in 0..TERRAIN_SAMPLES * TERRAIN_SAMPLES {
        let row_from_the_south = TERRAIN_SAMPLES - 1 - index / TERRAIN_SAMPLES;
        let metres = terrain_height(row_from_the_south, index % TERRAIN_SAMPLES) as i16;
        encoder.write_all(&metres.to_be_bytes()).unwrap();
    }
    encoder.finish().unwrap()
}

#[test]
fn an_op_beside_180_degrees_reads_no_heights_around_the_earth() {
    let bucket = SrtmBucket::start();
    bucket.becomes(Bucket::Working);
    let server = Server::with_heights_from(&bucket.url);
    let owner = editor("owner");
    let region = [179.8, -16.6, 179.99, -16.5];
    let answer = server.run_on_terrain(&owner, json!({ "kind": "slope" }), region);
    let started = StartedOp::of(answer);
    server.done(&owner, &started);
    let summary = server.summary_of_raster(&owner, &started.asset);
    assert!(summary["bands"][0]["mean"].as_f64().unwrap() > 0.0);
    let cache = server.data_dir.path().join("dem_cache");
    let files: BTreeSet<_> = std::fs::read_dir(cache)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .collect();
    let beside_the_region = ["S17E178.hgt", "S17E179.hgt"].map(String::from);
    assert_eq!(files, beside_the_region.into());
}

#[test]
fn heights_are_downloaded_before_an_op_takes_a_place() {
    let bucket = SrtmBucket::start();
    let server = Server::with_heights_from(&bucket.url);
    let (first, second) = (editor("first"), editor("second"));
    let dem = server.upload_dem(&second, 64);
    let region = [7.25, 46.5, 7.35, 46.6];
    let same_heights = json!({ "kind": "bandmath", "expr": "b0" });
    let run = |bearer: &str, region| server.run_on_terrain(bearer, same_heights.clone(), region);
    let error = |answer: Response, status| {
        let refused = body(answer, status);
        refused["error"].as_str().unwrap().to_string()
    };

    let missing = error(run(&first, region), StatusCode::SERVICE_UNAVAILABLE);
    assert!(missing.contains("could not be downloaded"), "{missing}");
    assert!(!missing.contains("127.0.0.1"), "{missing}");

    let continent = json!({
        "input": "terrain", "op": { "kind": "slope" }, "cell_size": 1000.0,
        "region": [2.0, 44.0, 12.0, 52.0],
    });
    let requests = bucket.requests();
    let answer = server.post("/api/v1/raster-ops", &first, &continent);
    let too_many = error(answer, StatusCode::BAD_REQUEST);
    assert!(too_many.contains("smaller region"), "{too_many}");
    assert_eq!(bucket.requests(), requests);

    bucket.becomes(Bucket::Stalled);
    std::thread::scope(|scope| {
        let stalled = scope.spawn(|| run(&first, region));
        wait_until("the download", || {
            (bucket.requests() > requests).then_some(())
        });
        let busy = error(run(&first, region), StatusCode::TOO_MANY_REQUESTS);
        assert!(busy.contains("being downloaded"), "{busy}");
        assert_eq!(bucket.requests(), requests + 1);
        for _ in 0..3 {
            let slope = server.started(&second, &dem, json!({ "kind": "slope" }));
            server.done(&second, &slope);
        }
        assert!(!stalled.is_finished());
        let slow = error(stalled.join().unwrap(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(slow.contains("1 of 1 files"), "{slow}");
    });

    bucket.becomes(Bucket::Working);
    let started = StartedOp::of(run(&first, region));
    server.done(&first, &started);
    assert_heights_of_a_click(&server, &first, &started, region);
    let requests = bucket.requests();
    server.done(&second, &StartedOp::of(run(&second, region)));
    assert_eq!(bucket.requests(), requests);

    // a file that is gone when the op starts fails it and leaves no hole in the result
    let blocking_dem = server.upload_dem(&first, 1500);
    let blocking = [(); 3].map(|()| server.started(&first, &blocking_dem, slow_op()));
    let waiting = StartedOp::of(run(&first, region));
    let cache = server.data_dir.path().join("dem_cache");
    std::fs::remove_file(cache.join("N46E007.hgt")).unwrap();
    for op in &blocking {
        server.cancel(&first, &op.job);
    }
    let job = server.ended_job(&first, &waiting.job);
    assert_eq!(job["status"], "failed", "{job}");
    assert!(
        job["error"].as_str().unwrap().contains("N46E007.hgt"),
        "{job}"
    );
}

// scenes of 10 m cells over the place of the dem, in june and in september
struct ImageArchive {
    url: String,
    files_are_stalled: Arc<Mutex<bool>>,
    requests: Arc<Mutex<Vec<String>>>,
}

const IMAGE_CELLS: usize = 600;

// near infrared stays at 0.4, and shortwave infrared goes from 0.1 to 0.4 in the west: nbr falls from 0.6 to 0
fn image_file(name: &str) -> Vec<u8> {
    let (format, nodata) = match name.ends_with("scl.tif") {
        true => (SampleFormat::U8, None),
        false => (SampleFormat::U16, Some(Nodata::F64(0.0))),
    };
    let value = |(_, column): (usize, usize)| match name {
        _ if name.ends_with("scl.tif") => 4.0,
        _ if name.ends_with("nir.tif") => 5000.0,
        _ if name.contains("september") && column < IMAGE_CELLS / 2 => 5000.0,
        // shortwave infrared falls by 0.02 a year in the west until 2026
        _ if name.contains("june-") && column < IMAGE_CELLS / 2 => {
            let year = &name[name.find("june-").unwrap() + 5..][..4];
            2000.0 + 200.0 * (2026.0 - year.parse::<f64>().unwrap())
        }
        _ => 2000.0,
    };
    let params = CogParams {
        tile_width: 128,
        tile_height: 128,
        overview_levels: 2,
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: 400_000.0,
        origin_y: 5_200_000.0,
        pixel_width: CELL_METRES,
        pixel_height: CELL_METRES,
        compression: Compression::Deflate,
        format,
        nodata,
        ..CogParams::default()
    };
    let cells = (0..IMAGE_CELLS * IMAGE_CELLS)
        .map(|index| value((index / IMAGE_CELLS, index % IMAGE_CELLS)))
        .collect();
    let raster = Raster::from_vec(IMAGE_CELLS, IMAGE_CELLS, cells, CELL_METRES, f64::NAN).unwrap();
    let mut bytes = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &params, &mut bytes).unwrap();
    bytes.into_inner()
}

impl ImageArchive {
    fn start() -> ImageArchive {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let archive = ImageArchive {
            url: format!("http://{}", listener.local_addr().unwrap()),
            files_are_stalled: Arc::default(),
            requests: Arc::default(),
        };
        let url = archive.url.clone();
        let files_are_stalled = Arc::clone(&archive.files_are_stalled);
        let requests = Arc::clone(&archive.requests);
        std::thread::spawn(move || {
            let mut stalled = Vec::new();
            for connection in listener.incoming() {
                let mut request = BufReader::new(connection.unwrap());
                let mut first_line = String::new();
                request.read_line(&mut first_line).unwrap();
                let mut range = None;
                let mut line = String::new();
                while request.read_line(&mut line).unwrap() > 2 {
                    if let Some(bytes) = line.to_lowercase().strip_prefix("range: bytes=") {
                        let (first, last) = bytes.trim().split_once('-').unwrap();
                        range = Some((first.parse().unwrap(), last.parse().unwrap()));
                    }
                    line.clear();
                }
                let path = first_line.split(' ').nth(1).unwrap().to_string();
                let is_block = range.is_some_and(|(first, _): (usize, usize)| first > 0);
                if is_block && *files_are_stalled.lock().unwrap() {
                    stalled.push(request);
                    continue;
                }
                requests.lock().unwrap().push(path.clone());
                let (status, content) = match range {
                    None => ("200 OK", ImageArchive::search_answer(&url, &path)),
                    Some((first, last)) => {
                        let file = image_file(&path);
                        let end = file.len().min(last + 1);
                        ("206 Partial Content", file[first..end].to_vec())
                    }
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    content.len()
                );
                let _ = request.get_mut().write_all(head.as_bytes());
                let _ = request.get_mut().write_all(&content);
            }
        });
        archive
    }

    fn search_answer(url: &str, path: &str) -> Vec<u8> {
        let year = &path[path.find("datetime=").unwrap() + 9..][..4];
        let (name, day) = match path.contains("2026-09") {
            true => ("september".to_string(), "2026-09-10".to_string()),
            false => (format!("june-{year}"), format!("{year}-06-10")),
        };
        let asset = |asset: &str| {
            json!({ "href": format!("{url}/{name}/{asset}.tif"),
                "raster:bands": [{ "scale": 0.0001, "offset": -0.1 }] })
        };
        let item = json!({
            "id": name, "bbox": [7.0, 46.0, 8.0, 47.0],
            "properties": { "datetime": format!("{day}T10:30:00Z"), "eo:cloud_cover": 3.5, "platform": "a" },
            "assets": { "nir": asset("nir"), "swir": asset("swir"), "scl": asset("scl") },
        });
        json!({ "features": [item] }).to_string().into_bytes()
    }

    fn collections(&self) -> Value {
        json!([{
            "id": "scenes", "title": "Scenes", "credit": "Test images", "api": self.url,
            "collection": "scenes", "cell_size_metres": 10,
            "bands": { "nir": "nir", "swir2": "swir" },
            "clear_cells": { "asset": "scl", "values": [4] },
        }])
    }

    fn stall_files(&self, stalled: bool) {
        *self.files_are_stalled.lock().unwrap() = stalled;
    }

    fn requests(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn burn_from_june_to_september() -> Value {
    json!({
        "collection": "scenes", "measure": "nbr",
        "period": ["2026-09-01", "2026-09-30"], "compare_with": ["2026-06-01", "2026-06-30"],
        "region": [7.7, 46.92, 7.75, 46.94],
    })
}

const IMAGE_PERIODS: &str = "/api/v1/image-periods";

#[test]
fn the_difference_of_two_periods_is_a_private_raster_for_the_raster_ops() {
    let archive = ImageArchive::start();
    let server = Server::with_sources("", &archive.collections());
    let (owner, stranger) = (editor("owner"), editor("stranger"));

    let choices = body(
        server
            .http
            .get(format!("{}{IMAGE_PERIODS}", server.address))
            .send()
            .unwrap(),
        StatusCode::OK,
    );
    assert_eq!(
        choices["collections"][0]["measures"],
        json!(["nbr", "nir", "swir2"])
    );
    assert!(!choices.to_string().contains(&archive.url));

    let viewer = token("owner", json!({ "role": "viewer" }));
    let write = token(
        "owner",
        json!({ "token_use": "tool", "scope": ["tiletopia:read", "tiletopia:write"] }),
    );
    let requests = archive.requests();
    for refused in [viewer, write] {
        let answer = server.post(IMAGE_PERIODS, &refused, &burn_from_june_to_september());
        assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    }
    let mut at_an_address = burn_from_june_to_september();
    at_an_address["collection"] = json!("http://10.0.0.1/v1");
    let refused = body(
        server.post(IMAGE_PERIODS, &owner, &at_an_address),
        StatusCode::BAD_REQUEST,
    );
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("there is no collection"),
        "{refused}"
    );
    assert_eq!(archive.requests(), requests);

    let of_the_chat = token(
        "owner",
        json!({ "token_use": "tool", "scope": ["tiletopia:read", "tiletopia:raster-ops"] }),
    );
    let started =
        StartedOp::of(server.post(IMAGE_PERIODS, &of_the_chat, &burn_from_june_to_september()));
    assert_eq!(started.asset_type, "imagery");
    assert_eq!(started.grid["crs"], "EPSG:32632");
    server.done(&owner, &started);

    let raster = server.downloaded_raster(&owner, &started.asset);
    assert_eq!(
        raster.width() as u64,
        started.grid["columns"].as_u64().unwrap()
    );
    let (first, last) = (
        raster.get(0, 0).unwrap(),
        raster.get(0, raster.width() - 1).unwrap(),
    );
    assert!(
        (first + 0.6).abs() < 1e-6 && last.abs() < 1e-6,
        "{first} and {last}"
    );
    let summary = server.summary_of_raster(&owner, &started.asset);
    assert_eq!(summary["images"][0]["days"], json!(["2026-09-10"]));
    assert_eq!(summary["images"][1]["days"], json!(["2026-06-10"]));
    let burned_cells = raster.data().iter().filter(|value| **value < -0.27).count();
    assert!(burned_cells > 0 && burned_cells < raster.data().len());
    assert_eq!(
        summary["change"]["fell_square_metres"],
        burned_cells as f64 * 100.0
    );

    server.assert_hidden_from(
        &stranger,
        &[
            format!("/api/v1/assets/{}/raster.tif", started.asset),
            format!("/api/v1/assets/{}/imagery/tilejson.json", started.asset),
            format!("/api/v1/jobs/{}", started.job),
        ],
    );
    let burned = json!({ "kind": "bandmath", "expr": "b0 < -0.27" });
    let refused = server.run(&stranger, &started.asset, burned.clone());
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let burned = server.started(&owner, &started.asset, burned);
    server.done(&owner, &burned);
    let images = server
        .data_dir
        .path()
        .join(&started.asset)
        .join("input/images");
    assert!(!images.exists());
}

#[test]
fn a_trend_of_five_years_is_a_raster_with_named_bands_drawn_in_two_colours() {
    let archive = ImageArchive::start();
    let server = Server::with_sources("", &archive.collections());
    let owner = editor("owner");
    let mut asked = burn_from_june_to_september();
    let fields = asked.as_object_mut().unwrap();
    fields.remove("compare_with");
    fields.insert("result".into(), json!("trend"));
    fields.insert("first_year".into(), json!(2022));
    fields.insert("period".into(), json!(["2026-06-01", "2026-06-30"]));
    let started = StartedOp::of(server.post(IMAGE_PERIODS, &owner, &asked));
    server.done(&owner, &started);

    // west of the middle nbr is (0.4 - swir) / (0.4 + swir) with swir from 0.18 to 0.1, and east of it 0.6
    let raster = server.downloaded_raster(&owner, &started.asset);
    let (first, last) = (
        raster.get(0, 0).unwrap(),
        raster.get(0, raster.width() - 1).unwrap(),
    );
    assert!((0.04..0.07).contains(&first), "{first}");
    assert!(last.is_nan(), "{last}");
    let summary = server.summary_of_raster(&owner, &started.asset);
    assert_eq!(summary["band_names"].as_array().unwrap().len(), 3);
    assert_eq!(summary["images"].as_array().unwrap().len(), 5);
    assert_eq!(summary["trend"]["fell_square_metres"], 0.0);
    let rising = raster.data().iter().filter(|value| **value > 0.0).count();
    assert!(rising > 0);
    assert_eq!(
        summary["trend"]["rose_square_metres"],
        rising as f64 * 100.0
    );
}

#[test]
fn a_slow_archive_holds_up_no_job_and_a_download_goes_on_after_a_restart() {
    let archive = ImageArchive::start();
    let mut server = Server::with_sources("", &archive.collections());
    let (first, second) = (editor("first"), editor("second"));
    let dem = server.upload_dem(&second, 64);
    let run_as = |server: &Server, user: &str| {
        StartedOp::of(server.post(IMAGE_PERIODS, user, &burn_from_june_to_september()))
    };
    let run = |server: &Server| run_as(server, &first);
    archive.stall_files(true);
    let slow = run(&server);
    server.running_job(&first, &slow.job);
    let waiting = run(&server);
    // as many downloads as the server runs ops at once
    for user in [editor("third"), editor("fourth")] {
        let download = run_as(&server, &user);
        server.running_job(&user, &download.job);
    }
    for _ in 0..4 {
        let slope = server.started(&second, &dem, json!({ "kind": "slope" }));
        server.done(&second, &slope);
    }
    assert_eq!(server.job(&first, &waiting.job)["status"], "queued");
    server.running_job(&first, &slow.job);

    assert_eq!(server.cancel(&first, &waiting.job), StatusCode::OK);
    archive.stall_files(false);
    server.restart();
    server.done(&first, &slow);
    let raster = server.downloaded_raster(&first, &slow.asset);
    assert!((raster.get(0, 0).unwrap() + 0.6).abs() < 1e-6);

    archive.stall_files(true);
    let cancelled = run(&server);
    server.running_job(&first, &cancelled.job);
    let images = server
        .data_dir
        .path()
        .join(&cancelled.asset)
        .join("input/images");
    wait_until("the first file of the download", || {
        images.exists().then_some(())
    });
    server.cancel(&first, &cancelled.job);
    assert_eq!(
        server.ended_job(&first, &cancelled.job)["status"],
        "cancelled"
    );
    assert!(!images.exists());
}

fn raised_dem(side: usize, metres: impl Fn((usize, usize)) -> f64) -> Vec<u8> {
    tiff(side, CELL_METRES, |place| {
        place.1 as f64 * RISE_PER_CELL + metres(place)
    })
}

#[test]
fn two_surveys_of_an_owner_give_volumes_and_no_other_user_can_name_one() {
    let server = Server::start();
    let (owner, stranger) = (editor("owner"), editor("stranger"));
    let earlier = server.upload_dem(&owner, 300);
    let change = |(row, _): (usize, usize)| match row {
        0..100 => 2.0,
        100..200 => -1.0,
        _ => 0.0,
    };
    let later = server.upload(&owner, raised_dem(300, change), multipart::Form::new());
    let of_strangers = server.upload_dem(&stranger, 300);

    let height_change = |earlier: &str| json!({ "kind": "height_change", "earlier": earlier });
    let started = server.started(&owner, &later, height_change(&earlier));
    server.done(&owner, &started);
    let summary = server.summary_of_raster(&owner, &started.asset);
    for (name, on_the_grid) in [
        ("cut_cubic_metres", 3e6),
        ("fill_cubic_metres", 6e6),
        ("net_cubic_metres", 3e6),
    ] {
        // a square metre of utm is 0.056 % larger on the ground there
        let share = summary[name].as_f64().unwrap() / on_the_grid;
        assert!((share - 1.00056).abs() < 5e-5, "{name} {share}");
    }

    for (bearer, input, second) in [
        (&owner, &later, &of_strangers),
        (&stranger, &of_strangers, &earlier),
    ] {
        let refused = server.run(bearer, input, height_change(second));
        let refused = body(refused, StatusCode::NOT_FOUND);
        assert_eq!(refused["error"], format!("no asset {second}"));
        let assets = body(server.get("/api/v1/assets", bearer), StatusCode::OK);
        let text = assets.to_string();
        assert!(!text.contains("uploading"), "{text}");
    }
    for (second, reason) in [
        ("/etc/passwd", "is not the id of a raster"),
        (
            &started.asset.replace('-', "_"),
            "is not the id of a raster",
        ),
    ] {
        let refused = server.run(&owner, &later, height_change(second));
        let refused = body(refused, StatusCode::BAD_REQUEST);
        assert!(refused["error"].as_str().unwrap().contains(reason));
    }
}

#[test]
fn a_dem_is_compared_with_the_terrain_and_cut_to_an_outline() {
    let server = Server::start();
    let owner = editor("owner");
    stage_terrain(&server, 46, 7);
    let dem = server.upload_dem(&owner, 300);
    let against_terrain = json!({ "kind": "combine", "other": "terrain", "op": "subtract" });
    let started = server.started(&owner, &dem, against_terrain);
    server.done(&owner, &started);
    let difference = server.downloaded_raster(&owner, &started.asset);
    let (longitude, latitude) = (7.6888, 46.9446);
    let click = format!("/api/v1/elevation/point?lat={latitude}&lon={longitude}");
    let click = body(server.get(&click, &owner), StatusCode::OK);
    let terrain = click["elevation_m"].as_f64().unwrap();
    // the place is in column 21 and row 15
    let found = 21.0 * RISE_PER_CELL - difference.get(15, 21).unwrap();
    assert!((found - terrain).abs() < 5.0, "{found} {terrain}");

    // axum refuses a body over 2 MiB when a route sets no limit
    let (west, south, width) = (7.69, 46.93, 0.01);
    let mut ring: Vec<[f64; 2]> = (0..60_000)
        .map(|index| {
            let along = f64::from(index) / 60_000.0;
            [west + width * along, south + 1e-7 * along]
        })
        .collect();
    ring.extend([
        [west + width, south + width],
        [west, south + width],
        ring[0],
    ]);
    let outline = json!({ "kind": "clip_to_outline", "outline": [[ring]] });
    assert!(outline.to_string().len() > 2 << 20);
    let started = server.started(&owner, &dem, outline);
    server.done(&owner, &started);
    let asset = format!("/api/v1/assets/{}", started.asset);
    let asset = body(server.get(&asset, &owner), StatusCode::OK);
    let description = asset["description"].as_str().unwrap();
    assert!(description.contains("entries") && description.len() < 200);
    let cut = server.downloaded_raster(&owner, &started.asset);
    let kept = cut.data().iter().filter(|height| !height.is_nan()).count();
    // 0.01 degrees are 761 m and 1112 m there
    assert!((8_200..8_700).contains(&kept), "{kept}");
}

// sides a hair inside the cells named, so rounding on the way through degrees adds none
fn classed_area(class: &str, columns: [usize; 2], rows: [usize; 2]) -> Value {
    const INSIDE: f64 = 0.01;
    let to_degrees = projicio_core::Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let (west, east) = (columns[0] as f64 + INSIDE, columns[1] as f64 - INSIDE);
    let (north, south) = (rows[0] as f64 + INSIDE, rows[1] as f64 - INSIDE);
    let ring = [
        (west, north),
        (west, south),
        (east, south),
        (east, north),
        (west, north),
    ];
    let ring = ring.map(|(column, row)| {
        let (x, y) = (
            400_000.0 + column * CELL_METRES,
            5_200_000.0 - row * CELL_METRES,
        );
        let place = projicio_core::Coord3d::new(x, y, 0.0);
        let place = to_degrees.convert(place).unwrap();
        [place.x, place.y]
    });
    json!({ "class": class, "geometry": { "type": "Polygon", "coordinates": [ring] } })
}

#[test]
fn a_land_cover_map_keeps_its_names_and_its_examples_are_no_checks() {
    let server = Server::start();
    let (owner, stranger) = (editor("owner"), editor("stranger"));
    // heights rise to the east
    let image = server.upload_dem(&owner, 300);
    let examples = json!([
        classed_area("water", [10, 20], [10, 20]),
        classed_area("water", [50, 60], [200, 210]),
        classed_area("forest", [200, 210], [10, 20]),
        classed_area("forest", [280, 290], [200, 210]),
    ]);
    let map = server.started(
        &owner,
        &image,
        json!({ "kind": "land_cover", "examples": examples }),
    );
    server.done(&owner, &map);
    let summary = server.summary_of_raster(&owner, &map.asset);
    let classes = summary["areas"].as_array().unwrap();
    let names: Vec<&Value> = classes.iter().map(|class| &class["name"]).collect();
    assert_eq!(names, ["forest", "water"]);
    let colors: BTreeSet<&str> = classes
        .iter()
        .map(|class| class["color"].as_str().unwrap())
        .collect();
    assert!(colors.len() == 2 && colors.iter().all(|color| color.len() == 7));
    assert_eq!(summary["training"]["classes"][0]["examples"], 2);

    let clean = json!({ "kind": "sieve", "threshold": 5 });
    let cleaned = server.started(&owner, &map.asset, clean);
    server.done(&owner, &cleaned);
    let areas = &server.summary_of_raster(&owner, &cleaned.asset)["areas"];
    assert_eq!(areas[1]["name"], "water");

    // half of the first place is an example
    let checks = json!([
        classed_area("water", [15, 25], [10, 20]),
        classed_area("forest", [240, 250], [100, 110]),
    ]);
    let accuracy = json!({ "kind": "class_accuracy", "checks": checks });
    let checked = server.started(&owner, &cleaned.asset, accuracy.clone());
    server.done(&owner, &checked);
    assert_eq!(checked.asset_type, "geojson");
    let documents = format!("/api/v1/assets/{}/documents", checked.asset);
    let summary = server.get(&format!("{documents}/summary.json"), &owner);
    let summary = body(summary, StatusCode::OK);
    assert_eq!(summary["table"], json!([[100, 0], [0, 50]]));
    let note = summary["notes"][0].as_str().unwrap();
    assert!(note.starts_with("50 cells of the check places"), "{note}");

    // without the map in between nothing says what the examples were
    let deleted = server
        .http
        .delete(format!("{}/api/v1/assets/{}", server.address, map.asset))
        .bearer_auth(&owner)
        .send()
        .unwrap();
    assert!(deleted.status().is_success());
    let checked = server.started(&owner, &cleaned.asset, accuracy.clone());
    server.done(&owner, &checked);
    let summary = format!("/api/v1/assets/{}/documents/summary.json", checked.asset);
    let summary = body(server.get(&summary, &owner), StatusCode::OK);
    let notes = summary["notes"].to_string();
    assert!(notes.contains("not known which examples"), "{notes}");

    let refused = server.run(&stranger, &cleaned.asset, accuracy);
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
}
