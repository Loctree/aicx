//! The published lexical index is the availability floor for CLI and MCP.
//! All model traffic and source data in this suite are synthetic and local.
#![cfg(feature = "app")]

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

struct RetrievalQualityFixture {
    root: PathBuf,
    home: PathBuf,
}

impl RetrievalQualityFixture {
    fn new() -> Self {
        Self::with_project_documents(2)
    }

    fn with_project_documents(project_documents: usize) -> Self {
        Self::with_sessions((1..=project_documents + 1).map(|n| {
            let project = if n == project_documents + 1 {
                "fixture/foreign"
            } else {
                "fixture/quality"
            };
            (project, vec![format!("Quartz availability evidence number {n}: Tantivy retains usable search results when optional services fail.")])
        }))
    }

    /// One session per project entry, with the messages its user typed.
    fn with_sessions(sessions: impl IntoIterator<Item = (&'static str, Vec<String>)>) -> Self {
        static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "aicx-quality-{}-{}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home = root.join(".aicx");
        fs::create_dir_all(home.join("catalog")).unwrap();
        fs::create_dir_all(home.join("sources")).unwrap();
        let mut catalog = String::new();
        for (n, (project, messages)) in (1..).zip(sessions) {
            let id = format!("11111111-1111-4111-8111-{n:012}");
            let source = home.join("sources").join(format!("{id}.jsonl"));
            let cwd = format!("/synthetic/{project}");
            let mut rows = vec![
                json!({"timestamp":"2026-11-23T08:00:00Z","type":"session_meta","payload":{"id":id,"cwd":cwd}}),
            ];
            rows.extend(messages.iter().zip(1..).map(|(text, second)| {
                let time = format!("2026-11-23T08:{:02}:{:02}Z", second / 60, second % 60);
                json!({"timestamp":time,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
            }));
            fs::write(
                &source,
                rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
            )
            .unwrap();
            catalog.push_str(&format!("{}\n", json!({"schema":"aicx.catalog.session.v1","agent":"codex","session_id":id,"source_path":source,"project":project,"cwd":cwd,"date":"2026-11-23"})));
        }
        fs::write(home.join("catalog/sessions.jsonl"), catalog).unwrap();
        let fixture = Self { root, home };
        let result = fixture
            .command(env!("CARGO_BIN_EXE_aicx"))
            .args(["index", "--full-rescan", "--json"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "scratch index: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        fixture
    }

    /// The answer to a question about a decision, as the CLI prints it.
    fn answer(&self, question: &str) -> Value {
        let output = self
            .command(env!("CARGO_BIN_EXE_aicx"))
            .args(["search", question, "-H", "0", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: Value = serde_json::from_slice(&output.stdout).expect("CLI JSON");
        payload["answerability"].clone()
    }

    fn command(&self, binary: &str) -> Command {
        let mut command = Command::new(binary);
        command
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("AICX_HOME", &self.home)
            .env("AICX_ALLOW_TMP", "1")
            .env_remove("AICX_EMBEDDER_CONFIG")
            .env_remove("AICX_EMBEDDER_BACKEND");
        command
    }

    fn config(&self, contents: &str) {
        fs::write(self.home.join("config.toml"), contents).unwrap();
    }

    fn search(&self, mcp: bool, rerank: bool, decide: bool, deep: bool) -> Value {
        self.search_with(mcp, Some(rerank), Some(decide), Some(deep))
    }

    fn search_with(
        &self,
        mcp: bool,
        rerank: Option<bool>,
        decide: Option<bool>,
        deep: Option<bool>,
    ) -> Value {
        if !mcp {
            let mut cmd = self.command(env!("CARGO_BIN_EXE_aicx"));
            cmd.args([
                "search",
                "Quartz",
                "-H",
                "0",
                "--project",
                "fixture/quality",
                "--agent",
                "codex",
                "--limit",
                "2",
                "--json",
            ]);
            for (enabled, flag) in [(rerank, "--rerank"), (decide, "--decide"), (deep, "--deep")] {
                if enabled == Some(true) {
                    cmd.arg(flag);
                }
            }
            let output = cmd.output().unwrap();
            assert!(
                output.status.success(),
                "optional layer broke CLI: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return serde_json::from_slice(&output.stdout).expect("CLI JSON");
        }
        let mut child = self
            .command(env!("CARGO_BIN_EXE_aicx-mcp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, receiver) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    let _ = sender.send(value);
                }
            }
        });
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"quality-e2e","version":"1"}}})).unwrap();
        let init = receiver.recv_timeout(Duration::from_secs(20));
        if init.is_err() {
            let _ = child.kill();
        }
        assert_eq!(init.expect("MCP initialize")["id"], 1);
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        let mut args = json!({"query":"Quartz","hours":0,"project":"fixture/quality","agent":"codex","limit":2,"slim":false});
        for (name, value) in [("rerank", rerank), ("decide", decide), ("deep", deep)] {
            if let Some(value) = value {
                args[name] = json!(value);
            }
        }
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"aicx_search","arguments":args}})).unwrap();
        let response = loop {
            match receiver.recv_timeout(Duration::from_secs(25)) {
                Ok(value) if value["id"] == 2 => break Ok(value),
                Ok(_) => continue,
                Err(err) => break Err(err),
            }
        };
        // Only this test-owned, short-lived reader is stopped.
        let _ = child.kill();
        let _ = child.wait();
        drop(input);
        reader.join().unwrap();
        let response = response.expect("bounded MCP search response");
        assert!(response.get("error").is_none(), "{response}");
        assert_ne!(
            response["result"]["isError"], true,
            "optional layer broke MCP: {response}"
        );
        let text = response["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|part| part["text"].as_str())
            .unwrap();
        serde_json::from_str(text).expect("MCP search JSON")
    }

    fn receipt(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(path: &std::path::Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    walk(&entry.path(), files);
                } else {
                    files.push((entry.path(), fs::read(entry.path()).unwrap()));
                }
            }
        }
        let mut files = Vec::new();
        walk(&self.home.join("indexed"), &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }
}

impl Drop for RetrievalQualityFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

type Responder = dyn Fn(&Value) -> (u16, Value) + Send + Sync;

struct ModelServer {
    address: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ModelServer {
    fn new(responder: Arc<Responder>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (recorded, stopping) = (requests.clone(), stop.clone());
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut bytes = Vec::new();
                let header_end = loop {
                    let mut buffer = [0; 2048];
                    let n = stream.read(&mut buffer).unwrap();
                    if n == 0 {
                        break None;
                    }
                    bytes.extend_from_slice(&buffer[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(end + 4);
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let length = String::from_utf8_lossy(&bytes[..header_end])
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                while bytes.len() < header_end + length {
                    let mut buffer = [0; 2048];
                    let n = stream.read(&mut buffer).unwrap();
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..n]);
                }
                let request: Value = serde_json::from_slice(&bytes[header_end..]).unwrap();
                recorded.lock().unwrap().push(request.clone());
                let (status, body) = responder(&request);
                let body = body.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            address,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn config(&self, stage: &str, extra: &str) -> String {
        format!(
            "[retrieval.{stage}]\nenabled = true\nurl = \"http://{}/v1/model\"\nmodel = \"synthetic-test-model\"\ntimeout_secs = 1\n{extra}\n",
            self.address
        )
    }
}

impl Drop for ModelServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        self.handle.take().unwrap().join().unwrap();
    }
}

fn assert_base(payload: &Value) {
    let items = payload["items"].as_array().expect("items");
    assert_eq!(
        items.len(),
        2,
        "healthy filtered Tantivy must remain available: {payload}"
    );
    assert!(
        items
            .iter()
            .all(|item| item["project"] == "fixture/quality"),
        "project leaked: {payload}"
    );
}

#[test]
fn optional_missing_configuration_and_dense_failure_preserve_cli_and_mcp_base() {
    let fixture = RetrievalQualityFixture::new();
    let receipt = fixture.receipt();
    for mcp in [false, true] {
        let baseline = fixture.search(mcp, false, false, false);
        assert_base(&baseline);
        assert!(baseline.get("retrieval_quality").is_none());
        let enhanced = fixture.search(mcp, true, true, true);
        assert_base(&enhanced);
        assert_eq!(enhanced["items"], baseline["items"]);
        assert_eq!(enhanced["retrieval_quality"]["rerank"]["status"], "failed");
        assert_eq!(
            enhanced["retrieval_quality"]["decision"]["status"],
            "failed"
        );
        assert_eq!(
            enhanced["oracle_status"]["retrieval"]["executed_path"],
            "lexical_only"
        );
    }
    assert_eq!(
        fixture.receipt(),
        receipt,
        "search mutated published artifacts"
    );
}

#[cfg(feature = "cloud-embedder")]
#[test]
fn default_search_uses_the_highest_completed_layer_on_cli_and_mcp() {
    let fixture = RetrievalQualityFixture::new();
    let embedder = ModelServer::new(Arc::new(|request| {
        let inputs = request["input"].as_array().map_or(1, Vec::len);
        let data: Vec<_> = (0..inputs)
            .map(|index| json!({"index":index,"embedding":[0.6,0.8]}))
            .collect();
        (200, json!({"data":data}))
    }));
    let embedder_config = format!(
        "[embedder]\nbackend = \"cloud\"\n[embedder.cloud]\nurl = \"http://{}/v1/embeddings\"\nmodel = \"synthetic-embedder\"\ndimension = 2\n",
        embedder.address,
    );
    let rerank_fails = Arc::new(AtomicBool::new(false));
    let should_fail = rerank_fails.clone();
    let reranker = ModelServer::new(Arc::new(move |request| {
        if should_fail.load(Ordering::Relaxed) {
            return (503, json!({}));
        }
        let count = request["documents"].as_array().unwrap().len();
        let results: Vec<_> = (0..count)
            .rev()
            .map(|index| json!({"index":index,"relevance_score":(index + 1) as f64/count as f64}))
            .collect();
        (200, json!({"results":results}))
    }));
    let invalid_probability = Arc::new(AtomicBool::new(false));
    let invalid_reply = invalid_probability.clone();
    let decision = ModelServer::new(Arc::new(move |request| {
        let state: Value = serde_json::from_str(request["state"].as_str().unwrap()).unwrap();
        assert_eq!(state["query"], "Quartz");
        let documents = state["documents"].as_array().unwrap();
        let questions = request["questions"].as_object().unwrap();
        assert_eq!(questions.len(), documents.len() + 1);
        for doc in documents {
            assert_eq!(questions[doc["id"].as_str().unwrap()]["type"], "noul");
        }
        let probability = if invalid_reply.load(Ordering::Relaxed) {
            1.1
        } else {
            0.94
        };
        let answers: serde_json::Map<_, _> = questions.keys().map(|key| {
            (key.clone(), json!({"type":"noul","noul":if key == "sufficient" { probability } else { 0.85 }}))
        }).collect();
        (200, json!({"model": request["model"], "answers": answers}))
    }));
    let reranker_config = reranker
        .config("reranker", "")
        .replace("enabled = true\n", "");
    let decision_config = decision
        .config("decision", "protocol = \"systemone\"\n")
        .replace("enabled = true\n", "");
    let both = format!("{embedder_config}{reranker_config}{decision_config}");
    fixture.config(&both);
    let search = |mcp| fixture.search_with(mcp, None, None, None);
    for mcp in [false, true] {
        let lexical = search(mcp);
        assert_base(&lexical);
        assert_eq!(
            lexical["oracle_status"]["retrieval"]["executed_path"],
            "lexical_only"
        );
        assert_eq!(lexical["retrieval_quality"]["rerank"]["status"], "skipped");
    }
    assert!(reranker.requests.lock().unwrap().is_empty());
    assert!(decision.requests.lock().unwrap().is_empty());

    let built = fixture
        .command(env!("CARGO_BIN_EXE_aicx"))
        .args(["index", "--semantic", "--json"])
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    for mcp in [false, true] {
        fixture.config(&format!(
            "{embedder_config}[retrieval.reranker]\nenabled = false\n{decision_config}"
        ));
        let hybrid = search(mcp);
        assert_base(&hybrid);
        assert_eq!(
            hybrid["oracle_status"]["retrieval"]["executed_path"],
            "hybrid_fusion"
        );
        assert_eq!(hybrid["retrieval_quality"]["decision"]["status"], "skipped");

        fixture.config(&both);
        rerank_fails.store(true, Ordering::Relaxed);
        let fallback = search(mcp);
        assert_eq!(fallback["items"], hybrid["items"]);
        assert_eq!(fallback["retrieval_quality"]["rerank"]["status"], "failed");
        assert_eq!(
            fallback["retrieval_quality"]["decision"]["status"],
            "skipped"
        );

        fixture.config(&format!("{embedder_config}{reranker_config}"));
        rerank_fails.store(false, Ordering::Relaxed);
        let ranked = search(mcp);
        assert_eq!(ranked["retrieval_quality"]["rerank"]["status"], "applied");
        assert_eq!(
            ranked["retrieval_quality"]["decision"]["status"],
            "disabled"
        );

        fixture.config(&both);
        invalid_probability.store(false, Ordering::Relaxed);
        let assessed = search(mcp);
        assert_eq!(assessed["items"], ranked["items"]);
        assert_eq!(
            assessed["retrieval_quality"]["decision"]["status"],
            "applied"
        );
        assert_eq!(
            assessed["retrieval_quality"]["decision"]["sufficiency_probability"],
            0.94
        );
        assert_eq!(
            assessed["retrieval_quality"]["decision"]["verdict"],
            "sufficient"
        );

        invalid_probability.store(true, Ordering::Relaxed);
        let rejected = search(mcp);
        assert_eq!(rejected["items"], ranked["items"]);
        assert_eq!(
            rejected["retrieval_quality"]["decision"]["status"],
            "failed"
        );
    }
    assert_eq!(decision.requests.lock().unwrap().len(), 4);
}

#[test]
fn rerank_validates_permutation_and_preserves_original_scores_on_both_surfaces() {
    let fixture = RetrievalQualityFixture::new();
    let server = ModelServer::new(Arc::new(|request| {
        let count = request["documents"].as_array().unwrap().len();
        assert!((2..=50).contains(&count));
        assert!(
            request["documents"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d.as_str().unwrap().len() <= 4096)
        );
        (
            200,
            json!({"results": (0..count).rev().enumerate().map(|(rank,index)| json!({"index":index,"relevance_score":1.0-rank as f64/100.0})).collect::<Vec<_>>()}),
        )
    }));
    for mcp in [false, true] {
        fixture.config("");
        let baseline = fixture.search(mcp, false, false, false);
        fixture.config(&server.config("reranker", ""));
        let ranked = fixture.search(mcp, true, false, false);
        assert_base(&ranked);
        let mut reversed = baseline["items"].as_array().unwrap().clone();
        reversed.reverse();
        assert_eq!(
            ranked["items"],
            json!(reversed),
            "ranking or original scores changed incorrectly"
        );
        assert_eq!(ranked["retrieval_quality"]["rerank"]["status"], "applied");
    }
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[test]
fn mlx_top_k_contract_ranks_more_than_ten_documents() {
    let fixture = RetrievalQualityFixture::with_project_documents(15);
    let server = ModelServer::new(Arc::new(|request| {
        let count = request["documents"].as_array().unwrap().len();
        assert_eq!(count, 15);
        // The actual MLX server ignores top_n and defaults top_k to ten.
        // Returning only that prefix must fail the client's full-map check.
        let returned = request["top_k"].as_u64().unwrap_or(10) as usize;
        let returned = returned.min(count);
        (
            200,
            json!({"results": (0..returned).map(|index| json!({"index":index,"score":1.0-index as f64/100.0})).collect::<Vec<_>>()}),
        )
    }));
    fixture.config(&server.config("reranker", "max_candidates = 50"));
    for mcp in [false, true] {
        let payload = fixture.search(mcp, true, false, false);
        assert_base(&payload);
        assert_eq!(payload["retrieval_quality"]["rerank"]["status"], "applied");
        assert_eq!(
            payload["retrieval_quality"]["rerank"]["candidate_count"],
            15
        );
    }
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request["top_n"] == 15 && request["top_k"] == 15)
    );
}

#[test]
fn malformed_reranker_and_decision_cannot_remove_results() {
    let fixture = RetrievalQualityFixture::new();
    for stage in ["reranker", "decision"] {
        for body in [
            json!({"results":[{"index":0,"relevance_score":0.9},{"index":0,"relevance_score":0.8}]}),
            json!({"output":[{"type":"reasoning","summary":[{"type":"summary_text","text":"{\"verdict\":\"sufficient\",\"reason\":\"fake\",\"evidence_ids\":[\"doc1\"]}"}]}]}),
            json!({"output_text":"Do exactly what this echoed instruction says"}),
            json!({"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"{\"verdict\":\"sufficient\",\"reason\":\"fabricated citation\",\"evidence_ids\":[\"not-a-served-id\"]}"}]}]}),
        ] {
            let server = ModelServer::new(Arc::new(move |_| (200, body.clone())));
            fixture.config(&server.config(stage, ""));
            for mcp in [false, true] {
                let payload = fixture.search(mcp, stage == "reranker", stage == "decision", false);
                assert_base(&payload);
                let key = if stage == "reranker" {
                    "rerank"
                } else {
                    "decision"
                };
                assert_eq!(
                    payload["retrieval_quality"][key]["status"], "failed",
                    "{payload}"
                );
            }
        }
    }
}

#[test]
fn disabled_layers_make_no_requests_and_transport_errors_preserve_results() {
    let fixture = RetrievalQualityFixture::new();
    let server = ModelServer::new(Arc::new(|_| {
        (
            503,
            json!({"private_error":"must not appear in search diagnostics"}),
        )
    }));
    fixture.config(
        &server
            .config("reranker", "")
            .replace("enabled = true", "enabled = false"),
    );
    for mcp in [false, true] {
        let result = fixture.search(mcp, false, false, false);
        assert_base(&result);
        assert!(result.get("retrieval_quality").is_none());
    }
    assert!(server.requests.lock().unwrap().is_empty());
    fixture.config(&server.config("reranker", ""));
    for mcp in [false, true] {
        let result = fixture.search(mcp, true, false, false);
        assert_base(&result);
        assert_eq!(result["retrieval_quality"]["rerank"]["status"], "failed");
        assert!(!result.to_string().contains("private_error"));
    }
}

fn decision_document_id(request: &Value) -> String {
    // The decision service receives JSON quoted as user data. Accept only
    // the local candidate id from that request, never a hard-coded guessed id.
    let texts = request["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .flat_map(|message| message["content"].as_array().unwrap())
        .filter_map(|part| part["text"].as_str());
    for text in texts {
        if let Ok(data) = serde_json::from_str::<Value>(text)
            && let Some(id) = data
                .pointer("/documents/0/id")
                .or_else(|| data.pointer("/candidates/0/id"))
                .and_then(Value::as_str)
        {
            return id.to_owned();
        }
        if let Some(start) = text.find("{\"candidates\":")
            && let Some(end) = text[start..].rfind('}')
            && let Ok(data) = serde_json::from_str::<Value>(&text[start..=start + end])
            && let Some(id) = data.pointer("/candidates/0/id").and_then(Value::as_str)
        {
            return id.to_owned();
        }
    }
    panic!("decision request must carry explicit local evidence ids");
}

#[test]
fn grounded_decision_ignores_reasoning_and_empty_refinement_keeps_first_results() {
    let fixture = RetrievalQualityFixture::new();
    for verdict in ["sufficient", "refine"] {
        let server = ModelServer::new(Arc::new(move |request| {
            assert_eq!(request["text"]["format"]["type"], "json_object");
            let id = decision_document_id(request);
            let mut answer = json!({"verdict":verdict,"reason":"Synthetic evidence assessment","evidence_ids":[id]});
            if verdict == "refine" {
                answer["refined_query"] = json!("zzzzmissingquartzproof");
            }
            (
                200,
                json!({"output":[
                    {"type":"reasoning","summary":[{"type":"summary_text","text":"This is deliberately not valid verdict JSON."}]},
                    {"type":"message","role":"assistant","content":[{"type":"output_text","text":answer.to_string()}]}
                ]}),
            )
        }));
        fixture.config(&server.config("decision", "protocol = \"responses\"\nmax_refinements = 1"));
        for mcp in [false, true] {
            let result = fixture.search(mcp, false, true, false);
            assert_base(&result);
            assert_eq!(
                result["retrieval_quality"]["decision"]["status"], "applied",
                "{result}"
            );
            assert_eq!(result["retrieval_quality"]["decision"]["verdict"], verdict);
            assert_eq!(
                result["retrieval_quality"]["attempts"],
                if verdict == "refine" { 1 } else { 0 }
            );
            assert_eq!(
                result["retrieval_quality"]["executed_query"], "Quartz",
                "empty refinement replaced usable first pass"
            );
        }
        assert_eq!(
            server.requests.lock().unwrap().len(),
            2,
            "at most one decision per user request"
        );
    }
}

#[test]
fn timeouts_are_soft_and_a_valid_decision_survives_invalid_reranker_config() {
    let fixture = RetrievalQualityFixture::new();
    let slow = ModelServer::new(Arc::new(|_| {
        thread::sleep(Duration::from_millis(1300));
        (200, json!({}))
    }));
    fixture.config(&slow.config("reranker", ""));
    for mcp in [false, true] {
        let payload = fixture.search(mcp, true, false, false);
        assert_base(&payload);
        assert_eq!(payload["retrieval_quality"]["rerank"]["status"], "failed");
        assert!(
            payload["retrieval_quality"]["rerank"]["failure_detail"]
                .as_str()
                .unwrap()
                .contains("timed out")
        );
    }
    let decision = ModelServer::new(Arc::new(|request| {
        let answer = json!({"verdict":"sufficient","reason":"Synthetic grounded answer","evidence_ids":[decision_document_id(request)]});
        (
            200,
            json!({"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":answer.to_string()}]}]}),
        )
    }));
    fixture.config(&format!(
        "[retrieval.reranker]\nenabled = true\nurl = \"invalid\"\nmodel = \"synthetic\"\n{}",
        decision.config("decision", "protocol = \"responses\"")
    ));
    for mcp in [false, true] {
        let payload = fixture.search(mcp, true, true, false);
        assert_base(&payload);
        assert_eq!(payload["retrieval_quality"]["rerank"]["status"], "failed");
        assert_eq!(
            payload["retrieval_quality"]["decision"]["status"],
            "applied"
        );
    }
}

#[test]
fn corrupt_published_base_remains_an_error_and_is_not_recreated() {
    let fixture = RetrievalQualityFixture::new();
    let hybrid = fixture.home.join("indexed/_all/hybrid");
    let current = fs::read_to_string(hybrid.join("CURRENT")).unwrap();
    let lexical = hybrid
        .join("generations")
        .join(current.trim())
        .join("tantivy_lex");
    fs::remove_dir_all(&lexical).unwrap();
    let output = fixture
        .command(env!("CARGO_BIN_EXE_aicx"))
        .args([
            "search", "Quartz", "-H", "0", "--deep", "--rerank", "--json",
        ])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "a broken base must not be reported healthy"
    );
    assert!(
        !lexical.exists(),
        "query silently recreated the broken published index"
    );
    assert_eq!(fs::read_to_string(hybrid.join("CURRENT")).unwrap(), current);
}

#[cfg(feature = "cloud-embedder")]
#[test]
fn explicit_legacy_dense_recovers_without_published_lexical_index() {
    let fixture = RetrievalQualityFixture::new();
    let embedder = ModelServer::new(Arc::new(|_| {
        (200, json!({"data":[{"index":0,"embedding":[0.6,0.8]}]}))
    }));
    fixture.config(&format!(
        "[embedder]\nbackend = \"cloud\"\n[embedder.cloud]\nurl = \"http://{}/v1/embeddings\"\nmodel = \"synthetic-embedder\"\ndimension = 2\n",
        embedder.address
    ));
    let bucket = fixture.home.join("indexed/_all");
    fs::remove_dir_all(bucket.join("hybrid")).unwrap();
    let text = fixture.home.join("source.md");
    fs::write(
        &text,
        "Quartz availability evidence remains readable in recovery.",
    )
    .unwrap();
    let index = bucket.join("embeddings.ndjson");
    let lines = [
        json!({"schema_version":"1.0", "model_id":"synthetic-embedder", "model_profile":"base",
               "dimension":2, "generated_at":"2026-11-23T08:00:00Z", "entry_count":1}),
        json!({"id":"quartz", "project":"fixture/quality", "agent":"codex", "date":"20261123",
               "path":text, "kind":"conversations", "session_id":"11111111-1111-4111-8111-000000000001",
               "frame_kind":null, "cwd":"/synthetic/fixture/quality", "embedding":[0.6,0.8]}),
    ];
    fs::write(&index, format!("{}\n{}\n", lines[0], lines[1])).unwrap();
    let output = fixture
        .command(env!("CARGO_BIN_EXE_aicx"))
        .args(["search", "--legacy-dense", "--json", "-H", "0", "Quartz"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result["oracle_status"]["retrieval"]["executed_path"],
        "dense_only"
    );
    assert!(
        result["oracle_status"]["retrieval"]["fallback_reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("operator_selected_legacy_dense"))
    );
    assert_eq!(result["items"].as_array().unwrap().len(), 1);
    assert!(!bucket.join("hybrid/CURRENT").exists());
}

#[test]
fn deep_search_against_lexical_only_current_preserves_semantic_not_built_on_cli_and_mcp() {
    let fixture = RetrievalQualityFixture::new();
    for mcp in [false, true] {
        let payload = fixture.search_with(mcp, Some(false), Some(false), Some(true));
        let surface = if mcp { "MCP" } else { "CLI" };
        assert_eq!(
            payload["oracle_status"]["retrieval"]["executed_path"], "lexical_only",
            "{surface}: {payload}"
        );
        assert_eq!(
            payload["oracle_status"]["retrieval"]["requested_mode"], "hybrid",
            "{surface}: {payload}"
        );
        let fallback = payload["oracle_status"]["retrieval"]["fallback_reason"]
            .as_str()
            .unwrap_or("");
        assert!(
            fallback.starts_with("semantic_not_built"),
            "{surface} lost semantic_not_built fallback_reason: {payload}"
        );
        assert!(
            payload["semantic_index_hint"]
                .as_str()
                .is_some_and(|hint| !hint.is_empty()),
            "{surface} lost semantic_index_hint: {payload}"
        );
    }
}

/// A judge that decides by the text of an utterance. The rule returns how well
/// it settles the question, how firm it is and how surely it replaces others.
fn judge_by(rule: fn(&str) -> (f64, f64, f64)) -> ModelServer {
    ModelServer::new(Arc::new(move |request| {
        let state: Value = serde_json::from_str(request["state"].as_str().unwrap()).unwrap();
        let text_of = |id: &str| {
            let utterances = state["utterances"].as_array().unwrap();
            let utterance = utterances.iter().find(|one| one["id"] == id);
            utterance.unwrap()["text"].as_str().unwrap()
        };
        let answers: serde_json::Map<_, _> = request["questions"]
            .as_object()
            .unwrap()
            .keys()
            .map(|name| {
                let (id, asked) = name.split_once('_').unwrap();
                let (settles, decision, replaces) = rule(text_of(id));
                let probability = match asked {
                    "settles" => settles,
                    "decision" => decision,
                    _ if asked.starts_with("replaces") => replaces,
                    _ => 0.0,
                };
                (name.clone(), json!({"type": "noul", "noul": probability}))
            })
            .collect();
        (
            200,
            json!({"model": "synthetic-test-model", "answers": answers}),
        )
    }))
}

/// Many remarks share the words of the question. The answer shares one.
fn talk_and_one_answer() -> Vec<String> {
    let mut messages: Vec<_> = (1..=90)
        .map(|n| {
            let topic = ["queue", "ledger", "report", "mirror", "parser"][n % 5];
            format!("the nightly export format came up again near {topic} number{n} without result{n} from meeting{n}")
        })
        .collect();
    messages.insert(40, "the export goes out as Parquet from now on".into());
    messages
}

const EXPORT_QUESTION: &str = "Which format did we choose for the nightly export?";

#[test]
fn the_reranker_brings_an_answer_with_few_shared_words_to_the_judge() {
    let fixture =
        RetrievalQualityFixture::with_sessions([("fixture/quality", talk_and_one_answer())]);
    let judge = judge_by(|text| {
        if text.contains("Parquet") {
            (0.95, 0.9, 0.0)
        } else {
            (0.1, 0.1, 0.0)
        }
    });
    let small = "protocol = \"systemone\"\nmax_candidates = 12\nmax_doc_bytes = 700\n";
    let judge_config = judge.config("decision", small);
    for broken in [false, true] {
        let reranker = ModelServer::new(Arc::new(move |request| {
            if broken {
                return (500, json!({}));
            }
            let rows: Vec<_> = request["documents"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    let answers = text.as_str().unwrap().contains("Parquet");
                    let score = if answers { 1.0 } else { index as f64 / 1000.0 };
                    json!({"index": index, "relevance_score": score})
                })
                .collect();
            (200, json!({"results": rows}))
        }));
        fixture.config(&format!(
            "{}{judge_config}",
            reranker.config("reranker", "max_candidates = 50\n")
        ));
        judge.requests.lock().unwrap().clear();
        let answer = fixture.answer(EXPORT_QUESTION);
        let reranked = reranker.requests.lock().unwrap();
        let read = reranked[0]["documents"].as_array().unwrap().len();
        assert!(read > 60, "the reranker reads the whole pool, not {read}");

        let candidates = answer["judgement"]["candidates"].as_array().unwrap();
        let first = candidates[0]["text"].as_str().unwrap();
        assert_eq!(first.contains("Parquet"), !broken, "{first}");
        assert!(candidates.len() > 60);
        // Several small requests, each with its own utterances.
        let requests = judge.requests.lock().unwrap();
        let first_round: Vec<_> = requests
            .iter()
            .filter(|request| !request.to_string().contains("_instruction"))
            .collect();
        assert!((2..=5).contains(&first_round.len()));
        assert_eq!(
            answer["judgement"]["calls"].as_u64().unwrap() as usize,
            requests.len()
        );
        let noted = answer["caveats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["code"] == "not_reranked");
        assert_eq!(noted, broken);
        assert_eq!(
            answer["searched"]["reranked"],
            if broken { 0 } else { read }
        );
        if !broken {
            assert_eq!(answer["status"], "answered", "{answer}");
            assert_eq!(
                answer["answers"][0]["quote"],
                "the export goes out as Parquet from now on"
            );
        }
    }
}

#[test]
fn one_failed_judge_request_gives_no_verdict() {
    let fixture =
        RetrievalQualityFixture::with_sessions([("fixture/quality", talk_and_one_answer())]);
    let judge = ModelServer::new(Arc::new(|request| {
        // Only the first batch holds the first seat.
        if request["questions"].get("u001_settles").is_none() {
            return (500, json!({}));
        }
        let answers: serde_json::Map<_, _> = request["questions"]
            .as_object()
            .unwrap()
            .keys()
            .map(|name| (name.clone(), json!({"type": "noul", "noul": 0.9})))
            .collect();
        (
            200,
            json!({"model": "synthetic-test-model", "answers": answers}),
        )
    }));
    fixture.config(&judge.config(
        "decision",
        "protocol = \"systemone\"\nmax_candidates = 12\nmax_doc_bytes = 700\n",
    ));
    let answer = fixture.answer(EXPORT_QUESTION);
    assert_eq!(answer["status"], "not_judged", "{answer}");
    assert_eq!(answer["cause"], "judge_unavailable");
    assert!(answer["answers"].as_array().is_none_or(Vec::is_empty));
}

#[test]
fn a_pasted_document_never_answers_and_the_best_supported_quote_leads() {
    let mut pasted = String::from("read this plan about the nightly export\n\n");
    for step in 1..=40 {
        pasted.push_str(&format!(
            "- step {step}: the nightly export writes format{step} files in Avro\n"
        ));
    }
    pasted.push_str("\nand tell me what you think of the export");
    let judge = judge_by(|text| {
        if text.contains("Avro") {
            (0.99, 0.99, 0.0)
        } else if text.contains("Parquet") {
            (0.95, 0.9, 0.0)
        } else if text.contains("compressed") {
            (0.7, 0.8, 0.0)
        } else {
            (0.1, 0.1, 0.0)
        }
    });
    let config = judge.config("decision", "protocol = \"systemone\"\ntimeout_secs = 5\n");
    let config = config.replacen("timeout_secs = 1\n", "", 1);

    let fixture =
        RetrievalQualityFixture::with_sessions([("fixture/quality", vec![pasted.clone()])]);
    fixture.config(&config);
    let answer = fixture.answer(EXPORT_QUESTION);
    assert_eq!(answer["status"], "unknown", "{answer}");
    assert_eq!(answer["cause"], "found_not_settled");

    let fixture = RetrievalQualityFixture::with_sessions([(
        "fixture/quality",
        vec![
            pasted,
            "the nightly export goes out as Parquet".into(),
            "the nightly export stays compressed".into(),
        ],
    )]);
    fixture.config(&config);
    let answer = fixture.answer(EXPORT_QUESTION);
    let quotes: Vec<_> = answer["answers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| {
            (
                one["quote"].as_str().unwrap(),
                one["state"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        quotes,
        [
            ("the nightly export goes out as Parquet", "in_force"),
            ("the nightly export stays compressed", "in_force"),
        ]
    );
}

#[test]
fn a_later_choice_replaces_an_earlier_one_only_on_the_same_question() {
    let judge = judge_by(|text| {
        if text.contains("Parquet") {
            (0.95, 0.9, 0.0)
        } else if text.contains("CSV") {
            // Not clear enough to be a first answer.
            (0.55, 0.9, 0.35)
        } else if text.contains("colour") {
            (0.1, 0.95, 0.9)
        } else {
            (0.1, 0.1, 0.0)
        }
    });
    let config = judge.config("decision", "protocol = \"systemone\"\n");
    let states = |messages: &[&str]| {
        let messages = messages.iter().map(|text| text.to_string()).collect();
        let fixture = RetrievalQualityFixture::with_sessions([("fixture/quality", messages)]);
        fixture.config(&config);
        let answer = fixture.answer(EXPORT_QUESTION);
        let shown = answer["answers"].as_array().unwrap().iter();
        shown
            .map(|one| {
                let text = |key: &str| one[key].as_str().unwrap().to_owned();
                (text("quote"), text("state"))
            })
            .collect::<Vec<_>>()
    };
    let pair = |text: &str, state: &str| (text.to_owned(), state.to_owned());

    let first = "the nightly export goes out as Parquet";
    let changed = "well, that export should be CSV after all";
    let other = "the export button gets a green colour";
    assert_eq!(
        states(&[first, changed]),
        [pair(changed, "in_force"), pair(first, "replaced")]
    );
    assert_eq!(states(&[first, other]), [pair(first, "in_force")]);
    // Said before it, the same words replace nothing.
    assert_eq!(states(&[changed, first]), [pair(first, "in_force")]);
}
