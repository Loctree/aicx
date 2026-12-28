//! Bounded input for the catalog's conversation projection. The full parser
//! still owns provider framing within each batch.

use std::io::{BufReader, Read, Seek, SeekFrom};
use std::iter::Peekable;

use aicx_parser::engine::{
    AgentKind, DEFAULT_MAX_DOCUMENT_BYTES, DEFAULT_MAX_SOURCE_BYTES, DEFAULT_MAX_UNIT_BYTES,
    ReaderError, SourceArtifact, SourceFraming, SourceHandle,
};
use serde_json::{Map, Value};

use super::*;

const BATCH_BYTES: usize = 2 * 1024 * 1024;
// Keep ordinary Claude queue pairs in one parse batch. Oversized windows
// still use bounded memory and report the existing partitioned coverage.
const CLAUDE_QUEUE_BATCH_BYTES: usize = 2 * BATCH_BYTES + DEFAULT_MAX_UNIT_BYTES;
const RETAINED_BYTES: usize = crate::utterances::SESSION_BYTE_BUDGET as usize;

pub(super) fn project(
    entry: &CatalogEntry,
    path: &Path,
    allow: &crate::source_path::SourceAllowlist,
    agent: AgentKind,
    session_kind: Option<&str>,
) -> Result<(ParsedCatalogSource, ConversationCoverage)> {
    let source = crate::parser_dispatch::source_handle_for_file(
        agent,
        &entry.session_id,
        entry.logical_session_id.clone(),
        path,
    )?;
    let mut file = allow.open_file(path)?;
    let document = source.artifacts()[0].framing() == SourceFraming::WholeDocument;
    let limit = if document {
        DEFAULT_MAX_DOCUMENT_BYTES
    } else {
        DEFAULT_MAX_SOURCE_BYTES
    };
    let len = file.metadata()?.len();
    if len > limit as u64 {
        return Err(ReaderError::SourceTooLarge {
            actual_bytes: len,
            max_bytes: limit,
        }
        .into());
    }
    let mut projection = Projection {
        source: &source,
        entry,
        session_kind,
        frames: Vec::new(),
        workdirs: BTreeSet::new(),
        details: CoverageDetails::default(),
        retained_bytes: 0,
        batches: 0,
        accepted_batches: 0,
        unstable: false,
        crosses_batch_context: !matches!(agent, AgentKind::Claude | AgentKind::Gemini),
    };
    if document {
        // Gemini allows root metadata after the messages array. Read metadata
        // first so later keys govern every emitted message, including scope.
        let mut metadata = Map::new();
        let mut json = JsonValues::new((&mut file).take(len));
        json.expect(b'{')?;
        let mut first = true;
        while let Some(key) = json.field(&mut first)? {
            let capture = matches!(
                key.as_str(),
                "sessionId" | "startTime" | "lastUpdated" | "projectRoot" | "artifact"
            );
            match json.value(if capture { DEFAULT_MAX_UNIT_BYTES } else { 0 }) {
                Ok(Some(raw)) => {
                    metadata.insert(key, serde_json::from_slice(&raw)?);
                }
                Ok(None) if capture => projection.skip("oversized_document_metadata"),
                Ok(None) => {}
                // The second pass can still yield messages before a damaged
                // tail. The catalog paths supply the already-known identity.
                Err(_) if key == "messages" => break,
                Err(error) => return Err(error),
            }
        }
        file.seek(SeekFrom::Start(0))?;
        projection.document(JsonValues::new(file.take(len)), &mut metadata)?;
    } else {
        projection.lines(&mut file, len)?;
    }
    projection.finish()
}

struct Projection<'a> {
    source: &'a SourceHandle,
    entry: &'a CatalogEntry,
    session_kind: Option<&'a str>,
    frames: Vec<TimelineEntry>,
    workdirs: BTreeSet<String>,
    details: CoverageDetails,
    retained_bytes: usize,
    batches: usize,
    accepted_batches: usize,
    unstable: bool,
    crosses_batch_context: bool,
}

enum BatchLocators<'a> {
    Lines {
        rows: &'a [u64],
        header_rows: u64,
    },
    Document {
        first_message: u64,
        complete_messages: &'a [bool],
    },
}

impl BatchLocators<'_> {
    fn span(&self, (first, last): (u64, u64)) -> Option<(u64, u64)> {
        match self {
            Self::Lines { rows, header_rows } => {
                let original_row = |row: u64| {
                    let index = row.checked_sub(*header_rows + 1)?;
                    rows.get(usize::try_from(index).ok()?).copied()
                };
                Some((original_row(first)?, original_row(last)?))
            }
            Self::Document { .. } => Some((first, last)),
        }
    }

    fn block(&self, block: Option<u64>) -> Option<Option<u64>> {
        match self {
            Self::Lines { .. } => Some(block),
            Self::Document {
                first_message,
                complete_messages,
            } => {
                let block = block?;
                let complete = complete_messages.get(usize::try_from(block).ok()?)?;
                complete.then_some(Some(first_message.checked_add(block)?))
            }
        }
    }
}

impl Projection<'_> {
    fn document<R: Read>(
        &mut self,
        mut json: JsonValues<R>,
        metadata: &mut Map<String, Value>,
    ) -> Result<()> {
        json.expect(b'{')?;
        let mut first_field = true;
        let mut messages = Vec::new();
        let mut complete_messages = Vec::new();
        let mut first_message_index = 0u64;
        let mut recovered = false;
        let mut seen_message_array = false;
        let mut duplicate_message_array = false;
        let read = (|| -> Result<()> {
            while let Some(key) = json.field(&mut first_field)? {
                if key != "messages" {
                    json.value(0)?;
                    continue;
                }
                json.expect(b'[')?;
                duplicate_message_array |= seen_message_array;
                seen_message_array = true;
                let mut first_message = true;
                let mut bytes = 0;
                while json.has_item(b']', &mut first_message)? {
                    let (message, size, complete) = self.document_message(&mut json)?;
                    messages.push(message);
                    complete_messages.push(complete);
                    bytes += size;
                    recovered = true;
                    if bytes >= BATCH_BYTES || messages.len() >= 4096 {
                        let count = messages.len() as u64;
                        self.document_batch(
                            metadata,
                            &mut messages,
                            first_message_index,
                            &complete_messages,
                        )?;
                        first_message_index += count;
                        complete_messages.clear();
                        bytes = 0;
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = read {
            if !recovered {
                return Err(error);
            }
            self.malformed();
        }
        self.document_batch(
            metadata,
            &mut messages,
            first_message_index,
            &complete_messages,
        )?;
        if duplicate_message_array {
            // The full decoder uses the last occurrence of a duplicate field.
            // Neither array can use the streamed offsets as canonical locators.
            self.malformed();
            for frame in &mut self.frames {
                frame.utterance_provenance = None;
            }
        }
        Ok(())
    }

    fn document_message<R: Read>(
        &mut self,
        json: &mut JsonValues<R>,
    ) -> Result<(Value, usize, bool)> {
        json.expect(b'{')?;
        let mut first = true;
        let mut fields = Map::new();
        let mut bytes = 2;
        let mut complete = true;
        while let Some(key) = json.field(&mut first)? {
            let cap = DEFAULT_MAX_UNIT_BYTES.saturating_sub(bytes + key.len() + 4);
            let Some(raw) = json.value(cap)? else {
                self.skip("oversized_document_message_field");
                complete = false;
                continue;
            };
            bytes += key.len() + raw.len() + 4;
            match serde_json::from_slice::<Value>(&raw) {
                Ok(value) => {
                    fields.insert(key, value);
                }
                Err(_) => {
                    self.malformed();
                    complete = false;
                }
            }
        }
        Ok((Value::Object(fields), bytes, complete))
    }

    fn lines(&mut self, file: &mut std::fs::File, len: u64) -> Result<()> {
        let agent = self.source.agent();
        let active = if agent == AgentKind::Omp {
            let active = self.omp_branch(BufReader::new((&mut *file).take(len)))?;
            file.seek(SeekFrom::Start(0))?;
            Some(active)
        } else {
            None
        };
        let mut reader = BufReader::new(file.take(len));
        let mut cwd = None;
        let mut batch = Vec::new();
        let mut batch_rows = Vec::new();
        let mut batch_cwd = cwd.clone();
        let mut omp_header = None;
        let mut line_no = 0;
        let mut last_enqueue = None;
        loop {
            line_no += 1;
            let record =
                match crate::sanitize::read_line_capped(&mut reader, DEFAULT_MAX_UNIT_BYTES + 2) {
                    Ok(Some(record)) => record,
                    Ok(None) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                        self.malformed();
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
            let line = record.line.trim_end_matches('\n');
            let line = line.strip_suffix('\r').unwrap_or(line);
            if record.exceeded || line.len() > DEFAULT_MAX_UNIT_BYTES {
                self.skip("oversized_jsonl_record");
                continue;
            }
            if line.trim().is_empty() {
                continue;
            }
            if let Some(active) = &active {
                if omp_header.is_none() && is_omp_header(line) {
                    omp_header = Some(line.to_owned());
                }
                if !active.contains(&line_no) {
                    continue;
                }
            }
            let queue_window = last_enqueue.is_some_and(|ordinal| {
                (line_no - ordinal) as u64 <= aicx_parser::adapters::claude::QUEUE_WINDOW_ROWS
            });
            let batch_limit = if queue_window {
                CLAUDE_QUEUE_BATCH_BYTES
            } else {
                BATCH_BYTES
            };
            if batch.len() >= batch_limit {
                self.line_batch(
                    std::mem::take(&mut batch),
                    &batch_rows,
                    batch_cwd.take(),
                    omp_header.as_deref(),
                )?;
                batch_rows.clear();
                batch_cwd = cwd.clone();
                last_enqueue = None;
            }
            if agent == AgentKind::Claude
                && let Ok(value) = serde_json::from_str::<Value>(line)
            {
                // Claude segments carry cwd forward when a row omits it.
                if let Some(path) = value
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|path| !path.is_empty())
                {
                    cwd = Some(path.to_owned());
                }
                // Queued user text can be duplicated by a later delivered
                // message. The canonical adapter only pairs within a batch.
                self.crosses_batch_context |=
                    value.get("type").and_then(Value::as_str) == Some("queue-operation");
                if value.get("type").and_then(Value::as_str) == Some("queue-operation")
                    && value.get("operation").and_then(Value::as_str) == Some("enqueue")
                {
                    last_enqueue = Some(line_no);
                }
            }
            batch.extend_from_slice(record.line.as_bytes());
            batch_rows.push(line_no as u64);
        }
        if !batch.is_empty() {
            self.line_batch(batch, &batch_rows, batch_cwd, omp_header.as_deref())?;
        }
        Ok(())
    }

    fn omp_branch(&mut self, mut reader: impl std::io::BufRead) -> Result<HashSet<usize>> {
        let mut links = HashMap::new();
        let mut leaf = None;
        let mut bytes: usize = 0;
        let mut line_no = 0;
        loop {
            line_no += 1;
            let record =
                match crate::sanitize::read_line_capped(&mut reader, DEFAULT_MAX_UNIT_BYTES + 2) {
                    Ok(Some(record)) => record,
                    Ok(None) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
                    Err(error) => return Err(error.into()),
                };
            if record.exceeded {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&record.line) else {
                continue;
            };
            if let Some((id, parent)) = aicx_parser::adapters::omp::session_tree_entry(&value) {
                bytes += id.len() + parent.map_or(0, str::len) + 128;
                if bytes > RETAINED_BYTES {
                    return Err(ProjectionTopologyLimit.into());
                }
                leaf = Some(id.to_owned());
                links.insert(id.to_owned(), (line_no, parent.map(str::to_owned)));
            }
        }
        let mut branch = HashSet::new();
        while let Some(id) = leaf {
            let Some((line, parent)) = links.remove(&id) else {
                break;
            };
            branch.insert(line);
            leaf = parent;
        }
        Ok(branch)
    }

    fn line_batch(
        &mut self,
        batch: Vec<u8>,
        rows: &[u64],
        cwd: Option<String>,
        omp_header: Option<&str>,
    ) -> Result<()> {
        // These adapters require a session header even in a later run of
        // messages. Pass the identity already admitted by the catalog.
        let session_id = self
            .entry
            .logical_session_id
            .as_ref()
            .unwrap_or(&self.entry.session_id);
        let header = match self.source.agent() {
            AgentKind::Claude => {
                Some(serde_json::json!({"type": "system", "sessionId": session_id, "cwd": cwd}))
            }
            AgentKind::Gemini => {
                Some(serde_json::json!({"sessionId": session_id, "startTime": null}))
            }
            _ => None,
        };
        let header_rows = u64::from(header.is_some() || omp_header.is_some());
        let batch = if let Some(header) = header {
            let mut input = serde_json::to_vec(&header)?;
            input.push(b'\n');
            input.extend(batch);
            input
        } else if let Some(header) = omp_header {
            let mut input = header.as_bytes().to_vec();
            input.push(b'\n');
            input.extend(batch);
            input
        } else {
            batch
        };
        self.batch(batch, BatchLocators::Lines { rows, header_rows })
    }

    fn document_batch(
        &mut self,
        metadata: &mut Map<String, Value>,
        messages: &mut Vec<Value>,
        first_message: u64,
        complete_messages: &[bool],
    ) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        metadata.insert(
            "messages".to_owned(),
            Value::Array(std::mem::take(messages)),
        );
        let body = serde_json::to_vec(metadata)?;
        metadata.remove("messages");
        self.batch(
            body,
            BatchLocators::Document {
                first_message,
                complete_messages,
            },
        )
    }

    fn batch(&mut self, body: Vec<u8>, locators: BatchLocators<'_>) -> Result<()> {
        self.batches += 1;
        let original = &self.source.artifacts()[0];
        let mut artifacts = vec![SourceArtifact::memory(
            original.name(),
            body,
            original.framing(),
        )?];
        artifacts.extend_from_slice(&self.source.artifacts()[1..]);
        let batch = SourceHandle::new(
            self.source.agent(),
            self.source.source_id(),
            self.source.logical_session_id().map(str::to_owned),
            artifacts,
        )?;
        let parsed = match crate::parser_dispatch::parse_handle_detailed(&batch) {
            Ok(parsed) => parsed,
            Err(crate::parser_dispatch::ParseRefusal::Fatal {
                skipped_by_reason, ..
            }) => {
                for (reason, count) in skipped_by_reason {
                    if !reason.is_known_content() {
                        *self
                            .details
                            .partial_records
                            .entry(reason.as_str().into())
                            .or_default() += count as usize;
                    }
                }
                *self
                    .details
                    .uncertain
                    .entry("unparsed_batch".into())
                    .or_default() += 1;
                self.unstable = true;
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        self.accepted_batches += 1;
        let model = parsed.model();
        let coverage = coverage_from_model(model);
        self.unstable |= !coverage.cacheable();
        self.details.merge(&coverage.details());
        for path in model_recorded_workdirs(model) {
            if !self.workdirs.contains(&path) && self.reserve(path.len() + 64) {
                self.workdirs.insert(path);
            }
        }
        for mut frame in crate::output::timeline_entries_from_model(model) {
            if is_signal_frame(&frame) {
                // Native wake payloads must be matched to the ledger before
                // redaction. The retained-byte cap still applies to them.
                if frame.utterance_provenance.as_ref().is_none_or(|proof| {
                    proof.author_basis != crate::timeline::AuthorBasis::UnverifiedDelivery
                }) {
                    clean_signal_frame(&mut frame, &mut self.details);
                }
            } else {
                // Scope evidence can ride on a tool call. Its body cannot
                // enter the conversation projection and need not be kept.
                frame.message.clear();
                frame.message.shrink_to_fit();
            }
            frame.session_kind = self.session_kind.map(str::to_owned);
            // The model read synthetic batch bytes. Preserve original record
            // coordinates, but never claim the batch hash fingerprints the file.
            frame.source_sha256 = None;
            frame.source_line_span = match locators {
                BatchLocators::Lines { .. } => {
                    frame.source_line_span.and_then(|span| locators.span(span))
                }
                BatchLocators::Document { .. } => None,
            };
            frame.utterance_provenance = frame.utterance_provenance.and_then(|mut provenance| {
                let span = locators.span(provenance.source_span)?;
                let block = locators.block(provenance.source_block)?;
                provenance.rebase_native(&frame.agent, &frame.session_id, span, block);
                provenance.native_delivery = provenance.native_delivery.and_then(|mut delivery| {
                    let line = delivery.source_line;
                    delivery.source_line = locators.span((line, line))?.0;
                    Some(delivery)
                });
                Some(provenance)
            });
            // Catalog routing still supplies the legacy fallback used for
            // browsing and privacy. It is not a recorded provider workdir.
            if self.source.agent() == AgentKind::Claude && frame.cwd.is_none() {
                frame.cwd.clone_from(&self.entry.cwd);
            }
            let size = std::mem::size_of::<TimelineEntry>()
                + frame.message.len()
                + frame.session_id.len()
                + frame.source_path.as_ref().map_or(0, String::len)
                + frame.cwd.as_ref().map_or(0, String::len)
                + frame.utterance_provenance.as_ref().map_or(0, |provenance| {
                    std::mem::size_of_val(provenance.as_ref())
                        + provenance.event_key.len()
                        + provenance.provider_event_id.as_ref().map_or(0, String::len)
                        + provenance.native_delivery.as_ref().map_or(0, |receipt| {
                            receipt.source_row_sha256.len()
                                + receipt.provider_event_id.as_ref().map_or(0, String::len)
                        })
                })
                + frame
                    .scope_workdirs
                    .iter()
                    .map(|path| path.len() + 24)
                    .sum::<usize>();
            if self.reserve(size) {
                self.frames.push(frame);
            }
        }
        Ok(())
    }

    fn reserve(&mut self, size: usize) -> bool {
        if self.retained_bytes.saturating_add(size) > RETAINED_BYTES {
            *self
                .details
                .truncated
                .entry("retained_projection_limit".into())
                .or_default() += 1;
            return false;
        }
        self.retained_bytes += size;
        true
    }

    fn skip(&mut self, reason: &str) {
        *self
            .details
            .partial_records
            .entry(reason.into())
            .or_default() += 1;
    }

    fn malformed(&mut self) {
        self.skip("malformed");
        self.unstable = true;
    }

    fn finish(mut self) -> Result<(ParsedCatalogSource, ConversationCoverage)> {
        if self.accepted_batches == 0 && self.batches > 0 {
            anyhow::bail!("no readable batch in bounded conversation projection");
        }
        let partitioned_context = self.batches > 1 && self.crosses_batch_context;
        if partitioned_context {
            // Queue pairing, branching and related provenance can depend on
            // records outside this batch. Never certify a full canonical read.
            self.details
                .uncertain
                .insert("partitioned_parser_context".into(), 1);
        }
        if partitioned_context || !self.details.partial_records.is_empty() {
            for provenance in self
                .frames
                .iter_mut()
                .filter_map(|frame| frame.utterance_provenance.as_deref_mut())
            {
                provenance.scope_basis = aicx_parser::timeline::UtteranceScopeBasis::Unknown;
            }
        }
        let base = if self.unstable {
            ConversationCoverage::Uncacheable
        } else if self.details == CoverageDetails::default() {
            ConversationCoverage::CompleteVisible
        } else {
            ConversationCoverage::BoundedProjection {
                skipped_records: self.details.partial_records.values().sum(),
            }
        };
        Ok((
            ParsedCatalogSource {
                frames: self.frames,
                distill: None,
                recorded_workdirs: self.workdirs.into_iter().collect(),
                scope_windows_closed: false,
            },
            ConversationCoverage::WithDetails {
                base: Box::new(base),
                details: self.details,
            },
        ))
    }
}

fn is_omp_header(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .ok()
        .is_some_and(|value| value.get("type").and_then(Value::as_str) == Some("session"))
}

#[derive(Debug)]
pub(super) struct ProjectionTopologyLimit;

impl std::fmt::Display for ProjectionTopologyLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("session branch topology exceeds the bounded projection budget")
    }
}

impl std::error::Error for ProjectionTopologyLimit {}

/// A JSON value boundary reader. It retains at most one bounded value and can
/// drain large strings/containers without allocating their bodies. Retained
/// values still go through serde_json before entering the provider adapter.
struct JsonValues<R: Read> {
    bytes: Peekable<std::io::Bytes<BufReader<R>>>,
}

impl<R: Read> JsonValues<R> {
    fn new(reader: R) -> Self {
        Self {
            bytes: BufReader::new(reader).bytes().peekable(),
        }
    }

    fn next(&mut self) -> Result<u8> {
        Ok(self
            .bytes
            .next()
            .context("unexpected end of JSON document")??)
    }

    fn peek(&mut self) -> Result<u8> {
        match self.bytes.peek() {
            Some(Ok(byte)) => Ok(*byte),
            _ => self.next(),
        }
    }

    fn whitespace(&mut self) -> Result<()> {
        while self.peek()?.is_ascii_whitespace() {
            self.next()?;
        }
        Ok(())
    }

    fn expect(&mut self, expected: u8) -> Result<()> {
        self.whitespace()?;
        anyhow::ensure!(self.next()? == expected, "invalid JSON document delimiter");
        Ok(())
    }

    fn has_item(&mut self, end: u8, first: &mut bool) -> Result<bool> {
        self.whitespace()?;
        if self.peek()? == end {
            self.next()?;
            return Ok(false);
        }
        if !*first {
            self.expect(b',')?;
            self.whitespace()?;
            anyhow::ensure!(self.peek()? != end, "trailing JSON comma");
        }
        *first = false;
        Ok(true)
    }

    fn field(&mut self, first: &mut bool) -> Result<Option<String>> {
        if !self.has_item(b'}', first)? {
            return Ok(None);
        }
        anyhow::ensure!(self.peek()? == b'"', "expected a JSON object field");
        let key = self
            .value(DEFAULT_MAX_UNIT_BYTES)?
            .context("oversized JSON object field")?;
        self.expect(b':')?;
        Ok(Some(serde_json::from_slice(&key)?))
    }

    fn value(&mut self, cap: usize) -> Result<Option<Vec<u8>>> {
        self.whitespace()?;
        let first = self.peek()?;
        let primitive = !matches!(first, b'{' | b'[' | b'"');
        let mut bytes = Vec::new();
        let mut depth = 0usize;
        let mut quoted = false;
        let mut escaped = false;
        let mut exceeded = false;
        loop {
            let next = self.peek()?;
            if primitive && (matches!(next, b',' | b']' | b'}') || next.is_ascii_whitespace()) {
                anyhow::ensure!(!bytes.is_empty() || exceeded, "missing JSON value");
                break;
            }
            let byte = self.next()?;
            if bytes.len() < cap {
                bytes.push(byte);
            } else {
                exceeded = true;
            }
            if quoted {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = false;
                }
            } else {
                match byte {
                    b'"' => quoted = true,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.checked_sub(1).context("unbalanced JSON document")?
                    }
                    _ => {}
                }
            }
            if !primitive && depth == 0 && !quoted {
                break;
            }
        }
        Ok((!exceeded).then_some(bytes))
    }
}
