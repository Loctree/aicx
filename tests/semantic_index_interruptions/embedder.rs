//! Waiting for an embedding server that is away, slow or unhappy.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;

/// A server that sends exactly the given bytes, one connection a time.
fn raw_server(
    lab: &Lab,
    timeout_secs: u64,
    reply: impl Fn(&[String]) -> Vec<u8> + Send + 'static,
) -> Arc<AtomicUsize> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    // Ends with the test process. Nothing else can reach this port.
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut length, mut line) = (0, String::new());
            while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            if reader.read_exact(&mut body).is_err() {
                continue;
            }
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let texts = serde_json::from_value::<Vec<String>>(request["input"].clone()).unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(&reply(&texts));
        }
    });
    fs::write(
        lab.home.join("embedder.toml"),
        format!(
            "[embedder]\nbackend = \"cloud\"\n[embedder.cloud]\nurl = \"http://{address}/v1/embeddings\"\nmodel = \"test-model\"\ndimension = {DIM}\nbatch_size = 4\ntimeout_secs = {timeout_secs}\n"
        ),
    )
    .unwrap();
    calls
}

fn http(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn entry(index: usize, text: &str) -> serde_json::Value {
    let vector = vector_for(&blake3::hash(text.as_bytes()), DIM);
    serde_json::json!({"object": "embedding", "index": index, "embedding": vector})
}

/// Run until the first retry message or the end, whichever comes first.
fn first_wait(lab: &Lab, args: &[&str]) -> (Child, Option<String>) {
    let mut command = lab.command(args);
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    // A test started in the background may ignore Ctrl+C. A terminal does not.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            Ok(())
        })
    };
    let mut child = command.spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while stderr.read_line(&mut line).unwrap() > 0 {
        if line.contains("waiting for embedding server") {
            // Keep the pipe open and empty for the rest of the run.
            std::thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
            return (child, Some(line));
        }
        line.clear();
    }
    (child, None)
}

/// A complete answer was paid for. If it is unusable, asking again only
/// costs more.
#[test]
fn a_complete_but_unusable_answer_is_not_requested_again() {
    let short = |texts: &[String]| {
        let data: Vec<_> = texts[1..].iter().map(|text| entry(0, text)).collect();
        http("200 OK", &serde_json::json!({ "data": data }).to_string())
    };
    type Answer = Box<dyn Fn(&[String]) -> Vec<u8> + Send>;
    let answers: [(&str, Answer); 4] = [
        ("one vector missing", Box::new(short)),
        ("no JSON", Box::new(|_| http("200 OK", "<html>busy</html>"))),
        ("no vectors", Box::new(|_| http("200 OK", "{\"data\":[]}"))),
        ("a server error", Box::new(|_| http("500 Oops", "broken"))),
    ];
    for (what, answer) in answers {
        let mut lab = new_lab();
        lab.corpus(1, 30);
        let calls = raw_server(&lab, 30, answer);
        let started = Instant::now();
        lab.semantic().refused();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{what}");
        assert!(started.elapsed() < Duration::from_secs(20), "{what}");
        assert!(lab.checkpoint_rows().is_empty(), "{what}");
    }
}

/// The answer names the input of each vector. A server may send them in any
/// order, and a vector must never be attached to another passage.
#[test]
fn vectors_that_arrive_out_of_order_stay_with_their_passages() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    raw_server(&lab, 30, |texts| {
        let mut data: Vec<_> = texts.iter().enumerate().map(|(n, t)| entry(n, t)).collect();
        data.reverse();
        http("200 OK", &serde_json::json!({ "data": data }).to_string())
    });
    // Refusing such an answer would be fine as well.
    if lab.semantic().ok {
        published_hashes(&lab);
    }
}

#[test]
fn malformed_embedding_indices_are_not_retried_or_published() {
    for mode in ["partly missing", "duplicate", "out of range", "null"] {
        let mut lab = new_lab();
        lab.corpus(1, 30);
        let calls = raw_server(&lab, 30, move |texts| {
            assert!(texts.len() >= 2);
            let mut data: Vec<_> = texts.iter().enumerate().map(|(n, t)| entry(n, t)).collect();
            match mode {
                "partly missing" => {
                    data[1].as_object_mut().unwrap().remove("index");
                }
                "duplicate" => data[1]["index"] = 0.into(),
                "out of range" => data[1]["index"] = texts.len().into(),
                "null" => data[1]["index"] = serde_json::Value::Null,
                _ => unreachable!(),
            }
            http("200 OK", &serde_json::json!({ "data": data }).to_string())
        });
        let run = lab.semantic().refused();
        assert!(run.stderr.contains("index"), "{mode}: {}", run.stderr);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{mode}");
        assert!(lab.checkpoint_rows().is_empty(), "{mode}");
    }
}

/// The reason for a refusal is in its body, for example a wrong model name.
#[test]
fn a_rejected_request_still_shows_the_reason_the_server_gave() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    let reason = "model test-model is not loaded";
    raw_server(&lab, 30, move |_| http("400 Bad Request", reason));
    let run = lab.semantic().refused();
    assert!(run.stderr.contains("400"), "{}", run.stderr);
    assert!(run.stderr.contains(reason), "reason lost: {}", run.stderr);
}

/// A server that repeats its input in the error must not make us print it.
#[test]
fn a_rejection_never_shows_the_text_that_was_sent() {
    type Echo = fn(&str) -> String;
    let echoes: [(&str, Echo); 5] = [
        ("whole", |text| format!("cannot embed: {text}")),
        ("start", |text| {
            format!("cannot embed: {}...", &text[..text.len() / 2])
        }),
        ("middle", |text| {
            format!("bad token near {}", &text[30..text.len() - 20])
        }),
        ("JSON", |text| {
            serde_json::json!({"error": {"message": "bad input", "input": text}}).to_string()
        }),
        ("message in JSON", |text| {
            serde_json::json!({"error": {"message": format!("bad input {text}")}}).to_string()
        }),
    ];
    for (what, echo) in echoes {
        let mut lab = new_lab();
        lab.corpus(1, 30);
        raw_server(&lab, 30, move |texts| {
            http("400 Bad Request", &echo(&texts[0]))
        });
        let run = lab.semantic().refused();
        assert!(run.stderr.contains("400"), "{what}: {}", run.stderr);
        for word in ["harbour", "lantern", "saffron", "granite", "Decision"] {
            assert!(!run.stderr.contains(word), "{what}: {}", run.stderr);
        }
        assert!(!run.stderr.contains("session 1"), "{what}: {}", run.stderr);
    }
}

/// A password is encoded in the address, and a server may quote it decoded.
#[test]
fn a_rejection_hides_an_encoded_password_in_both_forms() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    raw_server(&lab, 30, |_| {
        http(
            "401 Unauthorized",
            "no access for some@one with pa:ss@word / pa%3Ass%40word",
        )
    });
    let config = lab.home.join("embedder.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        text.replace("http://", "http://some%40one:pa%3Ass%40word@"),
    )
    .unwrap();
    let run = lab.semantic().refused();
    assert!(run.stderr.contains("401"), "{}", run.stderr);
    for secret in ["pa:ss@word", "pa%3Ass%40word"] {
        assert!(!run.stderr.contains(secret), "{}", run.stderr);
    }
}

#[test]
fn the_pause_a_server_asks_for_is_respected() {
    for status in ["429 Too Many Requests", "503 Service Unavailable"] {
        let mut lab = new_lab();
        lab.session(1, &[message(1, 0)]);
        let first = Arc::new(Mutex::new(None::<Instant>));
        let waited = Arc::new(Mutex::new(None::<Duration>));
        let (begin, end) = (first.clone(), waited.clone());
        raw_server(&lab, 30, move |texts| {
            let mut begin = begin.lock().unwrap();
            if let Some(begin) = *begin {
                end.lock().unwrap().get_or_insert(begin.elapsed());
                let data: Vec<_> = texts.iter().enumerate().map(|(n, t)| entry(n, t)).collect();
                return http("200 OK", &serde_json::json!({ "data": data }).to_string());
            }
            *begin = Some(Instant::now());
            http(&format!("{status}\r\nRetry-After: 5"), "")
        });
        lab.semantic().succeeded();
        let waited = waited.lock().unwrap().unwrap();
        assert!(
            waited >= Duration::from_millis(4900),
            "{status}: {waited:?}"
        );
        assert!(waited < Duration::from_secs(15), "{status}: {waited:?}");
    }
}

/// Asking again before the time is up only makes the server angrier.
#[test]
fn a_pause_longer_than_the_retry_window_ends_the_run_at_once() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    let calls = raw_server(&lab, 30, |_| {
        http("429 Too Many Requests\r\nRetry-After: 86400", "")
    });
    let started = Instant::now();
    let run = lab.semantic().refused();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(run.stderr.contains("86400"), "{}", run.stderr);
}

/// `timeout_secs = 600` says that a batch may take that long. 0.17.7 waits.
#[test]
fn a_slow_batch_within_the_configured_timeout_is_accepted() {
    let mut lab = new_lab();
    lab.session(1, &[message(1, 0)]);
    let calls = raw_server(&lab, 600, |texts| {
        std::thread::sleep(Duration::from_secs(183));
        let data: Vec<_> = texts.iter().enumerate().map(|(n, t)| entry(n, t)).collect();
        http("200 OK", &serde_json::json!({ "data": data }).to_string())
    });
    let run = lab.semantic();
    assert!(
        run.ok,
        "given up after {} request(s): {}",
        calls.load(Ordering::SeqCst),
        run.stderr.lines().last().unwrap_or_default()
    );
}

#[test]
fn interrupting_the_wait_ends_the_run_at_once_and_frees_the_locks() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    lab.embedder.on_call(|call, _| match call {
        0..=2 => Reply::Vectors,
        _ => Reply::HangUp,
    });
    let (mut child, wait) = first_wait(&lab, &SEMANTIC);
    assert!(wait.is_some(), "the run did not wait");
    // By now the pauses are longer than the limit below.
    std::thread::sleep(Duration::from_secs(8));
    let started = Instant::now();
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    let status = child.wait().unwrap();
    assert!(started.elapsed() < Duration::from_secs(1), "slow to stop");
    assert_eq!(status.signal(), Some(libc::SIGINT));
    assert_eq!(lab.checkpoint_rows().len(), 6);
    lab.embedder.answer_everything();
    lab.embedder.take_inputs();
    let started = Instant::now();
    assert_eq!(lab.semantic().succeeded().asked.len(), 24);
    assert!(started.elapsed() < Duration::from_secs(30));
}

/// The embedder is away during unattended maintenance. Search has to work
/// meanwhile, and the run has to end by itself.
#[test]
fn search_works_while_scheduled_maintenance_waits_for_the_embedder() {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    let before = lab.current();
    lab.session(3, &[message(3, 0)]);
    lab.embedder.on_call(|_, texts| {
        if texts[0].contains("Decision") {
            Reply::HangUp
        } else {
            Reply::Vectors
        }
    });
    let started = Instant::now();
    let (mut child, wait) = first_wait(&lab, &["maintain", "--scheduled", "--json"]);
    assert!(wait.is_some(), "the run did not wait");
    for _ in 0..3 {
        let clock = Instant::now();
        lab.search("harbour");
        assert!(clock.elapsed() < Duration::from_secs(10), "search waited");
    }
    let second = lab.run(&["maintain", "--scheduled", "--json"]).succeeded();
    assert_eq!(second.report["status"], "skipped");
    assert!(child.try_wait().unwrap().is_none(), "it gave up already");
    assert!(!child.wait().unwrap().success());
    let waited = started.elapsed();
    eprintln!("scheduled maintenance gave up after {waited:.0?}");
    assert!(waited < Duration::from_secs(200));
    assert_eq!(lab.current(), before);
}
