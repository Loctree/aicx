//! Disk and time measurements for `aicx index --semantic`, one JSON object a
//! line. Run through `tools/measure_semantic_disk.sh`.

#[cfg(all(target_os = "macos", feature = "app", feature = "cloud-embedder"))]
#[path = "../tests/semantic_disk_acceptance/lab.rs"]
mod lab;

#[cfg(not(all(target_os = "macos", feature = "app", feature = "cloud-embedder")))]
fn main() {
    eprintln!("this measurement needs macOS disk images and the cloud-embedder feature");
    std::process::exit(2);
}

#[cfg(all(target_os = "macos", feature = "app", feature = "cloud-embedder"))]
fn main() {
    measure::main();
}

#[cfg(all(target_os = "macos", feature = "app", feature = "cloud-embedder"))]
mod measure {
    use super::lab::*;
    use aicx_retrieve::{MMAP_DENSE_PAYLOAD_FILE_NAME, TantivyAdapter};
    use serde_json::json;
    use std::collections::HashMap;
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::time::{Duration, Instant};

    const DIM: usize = 4096;

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match args[..] {
            [
                kind @ ("binary" | "legacy" | "segments"),
                place @ ("image" | "disk"),
                aicx,
                rows,
            ] => stored_rows(aicx, rows.parse().unwrap(), kind, place == "image"),
            ["embed", aicx, rows] => embed(aicx, rows.parse().unwrap()),
            ["release", old, new] => release_file(old, new),
            ["text", aicx, kind, mebibytes] => text(aicx, kind, mebibytes.parse().unwrap()),
            ["files", dir, ref steps @ ..] if !steps.is_empty() => {
                let steps: Vec<_> = steps.iter().map(|rows| rows.parse().unwrap()).collect();
                files(Path::new(dir), &steps)
            }
            _ => {
                eprintln!("see tools/measure_semantic_disk.sh");
                std::process::exit(2);
            }
        }
    }

    fn fresh_lexical_plan(chunks: &[aicx_retrieve::ChunkRef]) -> u64 {
        let bytes = TantivyAdapter::estimate_new_text(chunks).unwrap();
        4 * MIB + bytes + bytes / 4
    }

    fn chunks(lab: &Lab) -> Vec<aicx_retrieve::ChunkRef> {
        TantivyAdapter::open_existing(lab.generation())
            .unwrap()
            .read_all_chunks()
            .unwrap()
    }

    fn lexical_bytes(lab: &Lab) -> u64 {
        entries(&lab.generation().join("tantivy_lex"))
            .iter()
            .map(|file| fs::metadata(file).unwrap().len())
            .sum()
    }

    /// Passage id and text hash of every message in long sessions.
    fn passages(chunks: &[aicx_retrieve::ChunkRef]) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        for chunk in chunks {
            let body = &chunk.text[chunk.text.find("\n## ").unwrap() + 1..];
            let mut starts: Vec<_> = body.match_indices("\n## ").map(|(at, _)| at + 1).collect();
            starts.insert(0, 0);
            starts.push(body.len());
            let mut seen = HashMap::<String, usize>::new();
            for pair in starts.windows(2) {
                let hash = blake3::hash(&body.as_bytes()[pair[0]..pair[1]])
                    .to_hex()
                    .to_string();
                let ordinal = seen.entry(hash.clone()).or_default();
                rows.push((format!("{}:passage:{hash}:{ordinal}", chunk.id), hash));
                *ordinal += 1;
            }
        }
        rows
    }

    fn write_binary_rows(root: &Path, rows: &[(String, String)]) {
        let identity = root.file_stem().unwrap().to_str().unwrap().as_bytes();
        let threads = 6;
        std::thread::scope(|scope| {
            for part in rows.chunks(rows.len().div_ceil(threads)) {
                scope.spawn(move || {
                    for (id, hash) in part {
                        let mut key = blake3::Hasher::new();
                        key.update(&(id.len() as u64).to_le_bytes());
                        key.update(id.as_bytes());
                        key.update(hash.as_bytes());
                        let key = key.finalize();
                        let mut body = b"AICXVEC1".to_vec();
                        for v in vector_for(&blake3::Hash::from_hex(hash).unwrap(), DIM) {
                            body.extend_from_slice(&v.to_le_bytes());
                        }
                        let mut checksum = blake3::Hasher::new();
                        checksum
                            .update(identity)
                            .update(key.as_bytes())
                            .update(&body);
                        body.extend_from_slice(checksum.finalize().as_bytes());
                        let hex = key.to_hex();
                        let bucket = root.join(&hex[..2]);
                        fs::create_dir_all(&bucket).unwrap();
                        fs::write(bucket.join(format!("{hex}.bin")), body).unwrap();
                    }
                });
            }
        });
    }

    fn write_segments(root: &Path, rows: &[(String, String)]) {
        fs::create_dir_all(root).unwrap();
        let identity = root.file_stem().unwrap().to_str().unwrap();
        let mut checksum_base = blake3::Hasher::new();
        checksum_base.update(b"aicx.semantic-checkpoint.segment.v2\0");
        checksum_base.update(identity.as_bytes());
        for (number, batch) in rows.chunks(1024).enumerate() {
            let path = root.join(format!("{number:016x}.seg"));
            let mut file = std::io::BufWriter::new(fs::File::create(path).unwrap());
            for (row, (id, hash)) in batch.iter().enumerate() {
                let key = blake3::Hasher::new()
                    .update(&(id.len() as u64).to_le_bytes())
                    .update(id.as_bytes())
                    .update(hash.as_bytes())
                    .finalize();
                let mut data = Vec::with_capacity(64 + DIM * 4);
                data.extend_from_slice(key.as_bytes());
                for value in vector_for(&blake3::Hash::from_hex(hash).unwrap(), DIM) {
                    data.extend_from_slice(&value.to_le_bytes());
                }
                let offset = (row * (64 + DIM * 4)) as u64;
                let checksum = checksum_base
                    .clone()
                    .update(&(number as u64).to_le_bytes())
                    .update(&offset.to_le_bytes())
                    .update(&data)
                    .finalize();
                data.extend_from_slice(checksum.as_bytes());
                file.write_all(&data).unwrap();
            }
            file.flush().unwrap();
        }
    }

    /// Phase durations reported by the command itself.
    fn phases(stderr: &str) -> serde_json::Value {
        let mut found = serde_json::Map::new();
        for line in stderr.lines().filter(|line| line.contains("event=finish")) {
            let field = |name: &str| {
                let rest = &line[line.find(name)? + name.len()..];
                rest.split([' ', ']']).next().map(str::to_owned)
            };
            if let (Some(phase), Some(ms)) = (field("phase="), field("elapsed_ms=")) {
                found.insert(phase, ms.parse::<u64>().unwrap_or(0).into());
            }
        }
        found.into()
    }

    /// Publish `rows` finished vectors from a checkpoint, without embedding.
    ///
    /// A disk image shows every allocated byte but flushes several times slower
    /// than the disk below it. Take sizes from an image and times from a disk.
    fn stored_rows(aicx: &str, rows: usize, kind: &str, image: bool) {
        let volume = image.then(|| Volume::new(7000));
        let parent = volume
            .as_ref()
            .map_or_else(std::env::temp_dir, |volume| volume.mount.clone());
        let mut lab = Lab::inside(&parent, aicx, DIM);
        lab.session(1, &[message(1, 0)]);
        lab.semantic().succeeded();
        let manifest = lab.manifest();
        lab.corpus(rows / 1000, 1000);
        fs::remove_dir_all(lab.home.join("indexed")).unwrap();
        lab.run(&["index", "--json"]).succeeded();
        let text = chunks(&lab);
        let known = passages(&text);
        assert_eq!(known.len(), rows);
        let before = free_bytes(&parent);
        let checkpoint = match kind {
            "legacy" => lab.only_legacy(&manifest, known.iter().map(|(id, hash)| (id, hash))),
            "binary" => {
                let root = lab.legacy_path(&manifest).with_extension("bin-v1");
                write_binary_rows(&root, &known);
                root
            }
            "segments" => {
                let root = lab.legacy_path(&manifest).with_extension("bin-v2");
                write_segments(&root, &known);
                root
            }
            _ => unreachable!(),
        };
        let checkpoint_bytes = before.saturating_sub(free_bytes(&parent));
        let start = free_bytes(&parent);
        let clock = Instant::now();
        let (run, low) = lowest_free(&parent, || lab.semantic());
        let seconds = clock.elapsed().as_secs_f64();
        let run = run.succeeded();
        assert!(
            run.asked.is_empty(),
            "embedded {} passages",
            run.asked.len()
        );
        assert_eq!(run.count("dense_reused") as usize, rows);
        assert!(!checkpoint.exists());
        let payload = fs::metadata(lab.generation().join(MMAP_DENSE_PAYLOAD_FILE_NAME))
            .unwrap()
            .len();
        let lexical = fresh_lexical_plan(&text);
        let name = format!("publish {kind} rows");
        if !image {
            println!(
                "{}",
                json!({"measurement": name, "on": "disk", "rows": rows, "seconds": seconds,
                    "rows_per_second": rows as f64 / seconds, "phase_ms": phases(&run.stderr)})
            );
            return;
        }
        println!(
            "{}",
            json!({"measurement": name, "on": "image", "rows": rows, "dimension": DIM,
                "checkpoint_disk_bytes": checkpoint_bytes,
                "checkpoint_bytes_per_row": checkpoint_bytes / rows as u64,
                "planned_dense_bytes": payload, "fresh_lexical_estimate_bytes": lexical, "measured_peak_bytes": start - low,
                "final_lexical_bytes": lexical_bytes(&lab),
                "text_bytes": text.iter().map(|c| c.text.len()).sum::<usize>()})
        );
    }

    /// Embed through the product, so that every row takes its durable path.
    fn embed(aicx: &str, rows: usize) {
        let mut lab = Lab::new(aicx, DIM);
        lab.configure("test-model", "v1", DIM, 16);
        lab.corpus(rows / 100, 100);
        let clock = Instant::now();
        let run = lab.semantic().succeeded();
        let seconds = clock.elapsed().as_secs_f64();
        assert_eq!(run.asked.len(), rows);
        println!(
            "{}",
            json!({"measurement": "embed and checkpoint", "aicx": version(&lab), "rows": rows,
                "dimension": DIM, "seconds": seconds, "rows_per_second": rows as f64 / seconds,
                "phase_ms": phases(&run.stderr)})
        );
    }

    fn version(lab: &Lab) -> String {
        let output = lab.command(&["--version"]).output().unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Let the released version write the checkpoint, then rescue its rows.
    fn release_file(old: &str, new: &str) {
        let volume = Volume::new(1800);
        let mut lab = Lab::inside(&volume.mount, old, DIM);
        lab.configure("test-model", "v1", DIM, 16);
        lab.corpus(3, 100);
        lab.semantic().succeeded();
        let old_version = version(&lab);
        let legacy = lab.legacy_path(&lab.manifest());
        let bytes = fs::metadata(&legacy).unwrap().len();
        fs::remove_file(lab.hybrid().join("CURRENT")).unwrap();
        fs::remove_dir_all(lab.hybrid().join("generations")).unwrap();
        lab.use_binary(new);
        let run = lab.semantic().succeeded();
        lab.published();
        println!(
            "{}",
            json!({"measurement": "rescue a file written by the release", "writer": old_version,
                "reader": version(&lab), "rows": 300, "file_bytes": bytes,
                "file_bytes_per_row": bytes / 300, "reused": run.count("dense_reused"),
                "embedded": run.asked.len(), "file_removed": !legacy.exists()})
        );
    }

    /// A lexical-only build of a chosen kind of text, against its budget.
    fn text(aicx: &str, kind: &str, mebibytes: usize) {
        let volume = Volume::new(4000);
        let mut lab = Lab::inside(&volume.mount, aicx, 2);
        let mut counter = 0u64;
        for n in 1..=mebibytes {
            let messages: Vec<_> = (0..256)
                .map(|m| {
                    let mut out = String::new();
                    while out.len() < 4000 {
                        counter += 1;
                        match kind {
                            "words" => out.push_str(&message(n, m + out.len())),
                            // Every token is new, as in lists of short ids.
                            "ids" => {
                                out.push_str(&format!("{} ", base36(counter * 7_919 + 46_656)))
                            }
                            _ => panic!("unknown text kind {kind}"),
                        }
                    }
                    out
                })
                .collect();
            lab.session(n, &messages);
        }
        let start = free_bytes(&volume.mount);
        let ((run, extracts), low) = lowest_free(&volume.mount, || {
            let run = lab.run(&["index", "--json"]);
            (run, tree_bytes(&lab.home.join("extracts")))
        });
        run.succeeded();
        // A second build writes only the index, not the extracts again.
        let restart = free_bytes(&volume.mount);
        let (run, relow) = lowest_free(&volume.mount, || {
            lab.run(&["index", "--full-rescan", "--json"])
        });
        run.succeeded();
        let text = chunks(&lab);
        println!(
            "{}",
            json!({"measurement": "lexical build", "text": kind, "sessions": text.len(),
                "text_bytes": text.iter().map(|c| c.text.len()).sum::<usize>(),
                "extract_bytes": extracts, "planned_bytes": fresh_lexical_plan(&text),
                "measured_peak_bytes": restart - relow,
                "first_build_peak_with_extracts": start - low,
                "final_lexical_bytes": lexical_bytes(&lab)})
        );
    }

    fn base36(mut n: u64) -> String {
        let mut out = Vec::new();
        while n > 0 {
            out.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize]);
            n /= 36;
        }
        String::from_utf8(out).unwrap()
    }

    fn tree_bytes(dir: &Path) -> u64 {
        entries(dir)
            .iter()
            .map(|path| match path.is_dir() {
                true => tree_bytes(path),
                false => fs::metadata(path).map_or(0, |meta| meta.len()),
            })
            .sum()
    }

    /// The checkpoint's directory layout alone, with small files: 256 buckets
    /// and one file a row. The directory grows through the given sizes, so the
    /// numbers show how the cost of one more row changes with its size.
    fn files(parent: &Path, steps: &[usize]) {
        let largest = *steps.last().unwrap();
        let home = parent.join(unique("aicx-files"));
        let root = home.join("rows");
        let path = |n: usize| {
            let hex = blake3::hash(&n.to_le_bytes()).to_hex().to_string();
            root.join(&hex[..2]).join(format!("{hex}.bin"))
        };
        for bucket in 0..256 {
            fs::create_dir_all(root.join(format!("{bucket:02x}"))).unwrap();
        }
        let ms = |time: Duration| time.as_secs_f64() * 1000.0;
        let mut have = 0;
        for &rows in steps {
            let clock = Instant::now();
            std::thread::scope(|scope| {
                for t in 0..6 {
                    let path = &path;
                    scope.spawn(move || {
                        for n in (have + t..rows).step_by(6) {
                            fs::write(path(n), [7u8; 104]).unwrap();
                        }
                    });
                }
            });
            let create = clock.elapsed();
            // The product opens rows one after another, in passage order.
            let sample = rows.min(20_000);
            let clock = Instant::now();
            for n in 0..sample {
                assert_eq!(fs::read(path(n * (rows / sample))).unwrap().len(), 104);
            }
            let read = clock.elapsed();
            println!(
                "{}",
                json!({"measurement": "one file per row", "files": rows,
                    "created_per_second_6_threads_no_flush":
                        (rows - have) as f64 / create.as_secs_f64(),
                    "open_and_read_us_per_file": ms(read) * 1000.0 / sample as f64})
            );
            have = rows;
        }

        let clock = Instant::now();
        let mut listed = 0;
        for bucket in entries(&root) {
            for row in fs::read_dir(bucket).unwrap() {
                fs::remove_file(row.unwrap().path()).unwrap();
                listed += 1;
            }
        }
        let retire = clock.elapsed();
        assert_eq!(listed, largest);
        let flushed = flushed_row(&home);
        fs::remove_dir_all(&home).unwrap();
        println!(
            "{}",
            json!({"measurement": "list and delete rows", "files": largest,
                "deleted_per_second": largest as f64 / retire.as_secs_f64(),
                "flushed_4096d_row_ms": ms(flushed)})
        );
    }

    /// Mean time to write one 4096-dimension row file and flush it to disk.
    fn flushed_row(parent: &Path) -> Duration {
        let sample = 300;
        let dir = parent.join(unique("flush"));
        fs::create_dir_all(&dir).unwrap();
        let clock = Instant::now();
        for n in 0..sample {
            let mut file = fs::File::create(dir.join(n.to_string())).unwrap();
            file.write_all(&[7u8; 16_424]).unwrap();
            file.sync_all().unwrap();
        }
        let took = clock.elapsed() / sample;
        fs::remove_dir_all(&dir).unwrap();
        took
    }
}
