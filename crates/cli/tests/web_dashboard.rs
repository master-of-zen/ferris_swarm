//! Black-box checks against the same loopback server opened by the desktop launcher.
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant, UNIX_EPOCH},
};

use reqwest::{Client, RequestBuilder, StatusCode, multipart};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::{
    process::Child,
    time::{sleep, timeout},
};

fn command(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ferris-swarm"));
    cmd.current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env_remove("FERRIS_SWARM_TOKEN")
        .args(["web", "--no-open", "--no-mdns", "--data-dir", "library"])
        .stdout(Stdio::null());
    cmd
}

struct Dashboard {
    process: Child,
    client: Client,
    origin: String,
    session: String,
}

impl Dashboard {
    async fn start(home: &Path) -> Self {
        let path = home.join("library/open.html");
        let previous = fs::read(&path).ok();
        let mut process = tokio::process::Command::from(command(home))
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !path.is_file() || fs::read(&path).ok() == previous {
            assert!(
                Instant::now() < deadline && process.try_wait().unwrap().is_none(),
                "dashboard failed to start"
            );
            sleep(Duration::from_millis(50)).await;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
        let page = fs::read_to_string(path).unwrap();
        let (origin, key) = page.split_once("url=").unwrap().1.split_once("/#").unwrap();
        let session = key.split('"').next().unwrap().to_owned();
        assert!(origin.starts_with("http://127.0.0.1:") && session.len() >= 32);
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        Self {
            process,
            client,
            origin: origin.to_owned(),
            session,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
    fn get(&self, path: &str) -> RequestBuilder {
        self.client
            .get(self.url(path))
            .header("x-ferris-session", &self.session)
    }
    fn post(&self, path: &str) -> RequestBuilder {
        self.client
            .post(self.url(path))
            .header("x-ferris-session", &self.session)
    }
    async fn state(&self) -> Value {
        let response = self
            .get("/api/state")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let body = response.text().await.unwrap();
        assert!(
            !body.contains(&self.session)
                && !body.contains("fswarm://")
                && !body.contains("token_env")
        );
        serde_json::from_str(&body).unwrap()
    }
    async fn wait_for(&self, status: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let job = self.state().await["jobs"][0].take();
            if job["status"] == status {
                return job;
            }
            assert!(
                job["status"] != "failed" && Instant::now() < deadline,
                "expected {status}, got {} ({})",
                job["status"],
                job["error"]
            );
            sleep(Duration::from_millis(120)).await;
        }
    }
    fn upload(&self, name: &str, data: Vec<u8>, settings: &Value) -> RequestBuilder {
        let job = json!({"name":name,"settings":settings,"start":false});
        let file = multipart::Part::bytes(data).file_name("input.mp4");
        self.post("/api/jobs").multipart(
            multipart::Form::new()
                .text("job", job.to_string())
                .part("video", file),
        )
    }
    async fn quit(&mut self) {
        assert_eq!(
            self.post("/api/quit").send().await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        assert!(
            timeout(Duration::from_secs(15), self.process.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

#[tokio::test]
async fn hard_stop_during_upload_only_reclaims_managed_partial_files() {
    use tokio::{io::AsyncWriteExt, net::TcpStream};

    let home = tempdir().unwrap();
    let mut web = Dashboard::start(home.path()).await;
    let library = home.path().join("library");
    let unrelated = library.join(".ferris-stage-other");
    fs::create_dir(&unrelated).unwrap();
    fs::write(unrelated.join("source.media"), "existing file").unwrap();
    let host = web.origin.strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(host).await.unwrap();
    let job = json!({
        "name":"interrupted.mp4", "start":true,
        "settings":{"codec":"x264", "mode":"only", "preset":0, "crf":24}
    });
    // Hold the upload open with just the first MiB of an eight MiB request.
    let head = format!(
        "POST /api/jobs HTTP/1.1\r\nHost: {host}\r\nX-Ferris-Session: {}\r\n\
         Content-Length: 8388608\r\nContent-Type: multipart/form-data; boundary=sample\r\n\r\n\
         --sample\r\nContent-Disposition: form-data; name=\"job\"\r\n\r\n{job}\r\n\
         --sample\r\nContent-Disposition: form-data; name=\"video\"; filename=\"clip.mp4\"\r\n\r\n",
        web.session
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(&vec![1; 1 << 20]).await.unwrap();
    let partial = timeout(Duration::from_secs(10), async {
        loop {
            for entry in fs::read_dir(&library).unwrap() {
                let dir = entry.unwrap().path();
                let file = dir.join("incoming/source.media");
                if file.metadata().is_ok_and(|meta| meta.len() > 0) {
                    return dir;
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    web.process.kill().await.unwrap();
    drop(socket);
    assert!(partial.is_dir());
    let mut restored = Dashboard::start(home.path()).await;
    assert!(!partial.exists());
    assert_eq!(restored.state().await["jobs"], json!([]));
    assert_eq!(
        fs::read_to_string(unrelated.join("source.media")).unwrap(),
        "existing file"
    );
    restored.quit().await;
}

#[test]
fn web_launcher_does_not_replace_an_unrelated_file() {
    let home = tempdir().unwrap();
    let dir = home.path().join("library");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("open.html");
    fs::write(&path, "existing page").unwrap();
    assert!(
        !command(home.path())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "existing page");
}

#[tokio::test]
async fn dashboard_has_a_private_ephemeral_session_and_persistent_queue_limit() {
    let home = tempdir().unwrap();
    let mut web = Dashboard::start(home.path()).await;
    let html = web.client.get(web.url("/")).send().await.unwrap();
    assert_eq!(html.headers()["cache-control"], "no-store");
    assert!(
        html.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    assert!(!html.text().await.unwrap().contains(&web.session));
    for request in [
        web.client.get(web.url("/api/state")),
        web.client.post(web.url("/api/quit")),
        web.get("/api/state").header("Host", "another.invalid"),
        web.post("/api/quit")
            .header("origin", "https://another.invalid"),
        web.post("/api/quit").header("sec-fetch-site", "cross-site"),
        web.post("/download/00000000-0000-0000-0000-000000000000")
            .header("content-type", "application/x-www-form-urlencoded")
            .body("session=wrong"),
    ] {
        assert_eq!(
            request.send().await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    for limit in [0, 9] {
        assert_eq!(
            web.post("/api/queue")
                .json(&json!({"limit":limit}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    web.post("/api/queue")
        .json(&json!({"limit":2}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(command(home.path()).status().unwrap().success());
    assert_eq!(web.state().await["limit"], 2);
    web.quit().await;
    assert!(!home.path().join("library/open.html").exists());
    let mut new = Dashboard::start(home.path()).await;
    assert_eq!(
        new.client
            .get(new.url("/api/state"))
            .header("X-Ferris-Session", &web.session)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(new.state().await["limit"], 2);
    // Another program may have replaced the shortcut while the server ran.
    let path = home.path().join("library/open.html");
    fs::write(&path, "different file").unwrap();
    new.quit().await;
    assert_eq!(fs::read_to_string(path).unwrap(), "different file");
}

// Leave the original intact so its size and modification time survive a restore.
fn replace_with_same_size(path: &Path) {
    let size = path.metadata().unwrap().len();
    fs::rename(path, path.with_extension("held")).unwrap();
    let replacement = fs::File::create(path).unwrap();
    replacement.set_len(size).unwrap();
    replacement
        .set_modified(UNIX_EPOCH + Duration::from_secs(10))
        .unwrap();
}

#[tokio::test]
async fn browser_jobs_validate_uploads_retry_failed_work_and_stream_only_their_output() {
    let home = tempdir().unwrap();
    let input = home.path().join("input.mp4");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=192x108:rate=24:duration=3",
                "-c:v",
                "libx264",
                "-g",
                "24",
                "-preset",
                "ultrafast",
            ])
            .arg(&input)
            .status()
            .unwrap()
            .success()
    );
    let mut web = Dashboard::start(home.path()).await;
    let settings = json!({"codec":"x264","crf":19.8,"preset":0,"mode":"off"});
    for (name, size, status) in [
        ("../input.mp4", 1, StatusCode::BAD_REQUEST),
        ("empty.mp4", 0, StatusCode::BAD_REQUEST),
        ("huge.mp4", u64::MAX, StatusCode::INSUFFICIENT_STORAGE),
        ("input.mp4", 1024, StatusCode::NO_CONTENT),
    ] {
        let check = json!({"name":name,"settings":settings,"start":false,"size":size});
        assert_eq!(
            web.post("/api/jobs/check")
                .json(&check)
                .send()
                .await
                .unwrap()
                .status(),
            status
        );
    }
    for (name, raw) in [
        ("../input.mp4", vec![1]),
        ("empty.mp4", vec![]),
        (
            "list.mkv",
            b"ffconcat version 1.0\nfile '../../input.mp4'\n".to_vec(),
        ),
    ] {
        assert_eq!(
            web.upload(name, raw, &settings)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(web.state().await["jobs"], json!([]));
    let job: Value = web
        .upload("Résumé 'α'.mp4", fs::read(&input).unwrap(), &settings)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = job["id"].as_str().unwrap();
    let path = format!("/api/jobs/{id}");
    let download = format!("/download/{id}");
    let managed = home.path().join("library").join(id);
    assert_eq!(job["status"], "ready");
    let snapshot = web.state().await;
    assert_eq!(snapshot["jobs"][0]["settings"]["crf"], json!(19.8));
    assert!(
        snapshot["worker_issues"][id]
            .as_str()
            .unwrap()
            .contains("No paired workers")
    );
    assert!(managed.join("source.media").is_file());
    let request = |web: &Dashboard| {
        web.client
            .post(web.url(&download))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("session={}", web.session))
    };
    assert_eq!(
        request(&web).send().await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let start = json!({"action":"start"});
    let source = managed.join("source.media");
    replace_with_same_size(&source);
    assert_eq!(
        web.post(&path).json(&start).send().await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let rejected = web.wait_for("failed").await;
    assert!(rejected["started"].is_null());
    assert!(rejected["error"].as_str().unwrap().contains("changed"));
    fs::rename(source.with_extension("held"), &source).unwrap();
    web.post(&path)
        .json(&start)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let failed = web.wait_for("failed").await;
    assert!(failed["started"].is_null());
    assert!(failed["error"].as_str().unwrap().contains("paired workers"));
    let mut local = settings;
    local["mode"] = "only".into();
    web.post(&path)
        .json(&json!({"action":"configure","settings":local,"restart":false}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    web.post(&path)
        .json(&start)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let finished = web.wait_for("finished").await;
    assert_eq!(finished["report"]["verified_frames"], 72);
    assert!(
        finished["report"]["timings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["worker"] == "local")
    );
    assert!(
        !web.post(&path)
            .json(&start)
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    web.quit().await;
    assert!(!managed.join("source.media").exists() && !managed.join("work").exists());
    let mut web = Dashboard::start(home.path()).await;
    let file = request(&web)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(
        file.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .contains("filename*=UTF-8''")
    );
    assert_eq!(file.headers()["content-type"], "video/x-matroska");
    let content = file.bytes().await.unwrap();
    assert!(!content.is_empty());
    let output = managed.join("result.mkv");
    assert_eq!(content, fs::read(&output).unwrap());
    replace_with_same_size(&output);
    assert_eq!(
        request(&web).send().await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert!(
        web.state().await["jobs"][0]["error"]
            .as_str()
            .unwrap()
            .contains("changed")
    );
    fs::rename(output.with_extension("held"), &output).unwrap();
    assert_eq!(
        request(&web).send().await.unwrap().bytes().await.unwrap(),
        content
    );
    assert!(web.state().await["jobs"][0]["error"].is_null());
    web.quit().await;
    // A previously saved dashboard record has sizes but no stamps.
    let record = managed.join("job.json");
    let mut legacy: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    for field in ["source_stamp", "output_stamp", "label"] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    fs::write(record, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let mut web = Dashboard::start(home.path()).await;
    assert_eq!(
        request(&web).send().await.unwrap().bytes().await.unwrap(),
        content
    );
    web.client
        .delete(web.url(&path))
        .header("x-ferris-session", &web.session)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(!managed.exists() && input.is_file());
    assert_eq!(
        request(&web).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    web.quit().await;
}
