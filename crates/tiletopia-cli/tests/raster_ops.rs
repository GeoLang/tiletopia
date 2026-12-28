#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use jsonwebtoken::{EncodingKey, Header, encode};
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response, multipart};
use serde_json::{Value, json};
use terrano_core::{
    CogParams, CogReader, Compression, GeoKeyDirectory, Raster, SampleFormat, write_cog,
};

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const CELL_METRES: f64 = 10.0;
// 5 metres up for every 10 metres east
const RISE_PER_CELL: f64 = 5.0;

struct Server {
    process: Child,
    data_dir: tempfile::TempDir,
    address: String,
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
fn keep_four_processors() -> std::io::Result<()> {
    let size = std::mem::size_of::<libc::cpu_set_t>();
    unsafe {
        let mut allowed: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, size, &mut allowed) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut kept: libc::cpu_set_t = std::mem::zeroed();
        (0..libc::CPU_SETSIZE as usize)
            .filter(|processor| libc::CPU_ISSET(*processor, &allowed))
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
        let data_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let address = format!("http://127.0.0.1:{port}");
        let mut command = Command::new(env!("CARGO_BIN_EXE_tiletopia"));
        // safety: sched_getaffinity and sched_setaffinity are bare syscalls on stack values
        unsafe {
            command.pre_exec(keep_four_processors);
        }
        let process = command
            .args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()])
            .arg("--data-dir")
            .arg(data_dir.path())
            .env("TILETOPIA_JWT_SECRET", SECRET)
            .env("TILETOPIA_ION_BASE_URL", &address)
            .env_remove("TILETOPIA_AUTH_DISABLED")
            .env_remove("TILETOPIA_MEMORY_LIMIT_MIB")
            .env("TILETOPIA_WEBHOOK_ALLOW_PRIVATE_HOSTS", "true")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let server = Server {
            process,
            data_dir,
            address,
            http: Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap(),
        };
        wait_until("the server's first answer", || {
            server.is_healthy().then_some(())
        });
        server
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
        let answer = body(self.run(bearer, asset, op), StatusCode::ACCEPTED);
        StartedOp {
            asset: answer["id"].as_str().unwrap().to_string(),
            job: answer["job_id"].as_str().unwrap().to_string(),
            grid: answer["grid"].clone(),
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
fn a_viewer_and_a_token_without_the_write_scope_cannot_run_an_op() {
    let server = Server::start();
    let owner = editor("owner");
    let dem = server.upload_dem(&owner, 64);
    let tool = |scope: &str| token("owner", json!({ "token_use": "tool", "scope": [scope] }));
    let slope = json!({ "kind": "slope" });
    for refused in [
        token("owner", json!({ "role": "viewer" })),
        tool("tiletopia:read"),
    ] {
        let answer = server.run(&refused, &dem, slope.clone());
        assert_eq!(answer.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            server.get("/api/v1/raster-ops", &refused).status(),
            StatusCode::OK
        );
    }
    let started = server.started(&tool("tiletopia:write"), &dem, slope);
    assert_eq!(server.ended_job(&owner, &started.job)["status"], "done");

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
    request["request"]["cell_size_metres"] = json!(1.0);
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
        let job = server.ended_job(&owner, &started.job);
        assert_eq!(job["status"], "done", "{job}");
        let download = format!("/api/v1/assets/{}/raster.tif", started.asset);
        let answer = server.get(&download, &owner);
        first_band(answer.bytes().unwrap().to_vec(), server.data_dir.path())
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
    assert!(
        reason.contains("an op here may take 1 minute."),
        "{refused}"
    );
    assert!(refused["finest_cell_size"].is_number());
}
