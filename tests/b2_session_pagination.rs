#![cfg(feature = "app")]

//! Band 2 pagination contract for `aicx_session` (`mcp_session::show_session`):
//! lossless char-window paging over one canonical markdown, a body-less
//! `message_map`, `prefix_digest` continuity, and fail-closed parameters.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use aicx::mcp_session::{
    SessionShowPayload, SessionSurfaceError, ShowSessionRequest, show_session,
};

/// Mirrors `mcp_session::show::DEFAULT_SESSION_PAGE_CHARS` (not re-exported
/// from `mcp_session`; the re-export belongs to the integrator-owned module).
const DEFAULT_SESSION_PAGE_CHARS: usize = 20_000;
const SESSION_ID: &str = "0b2b0000-4444-7444-8444-000000000004";
const PROJECT: &str = ".claude/projects/-Volumes-work-repo";
const UNIQUE_MARKER: &str = "UNIQUE-MARKER-7f3a9c";

struct TempHome(PathBuf);

impl TempHome {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "aicx-b2-pagination-{label}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(path.join(PROJECT)).expect("temp home");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn aicx_home(&self) -> PathBuf {
        self.0.join(".aicx")
    }

    fn session_path(&self) -> PathBuf {
        self.0.join(PROJECT).join(format!("{SESSION_ID}.jsonl"))
    }

    /// Rewrite the whole session from `turns` (user/assistant alternating).
    fn write_turns(&self, turns: &[String]) {
        let mut file = fs::File::create(self.session_path()).expect("session");
        for (index, text) in turns.iter().enumerate() {
            writeln!(file, "{}", turn_line(index, text)).expect("turn");
        }
    }

    fn append_turn(&self, index: usize, text: &str) {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(self.session_path())
            .expect("append");
        writeln!(file, "{}", turn_line(index, text)).expect("turn");
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn turn_line(index: usize, text: &str) -> serde_json::Value {
    let timestamp = format!("2026-12-13T10:{:02}:{:02}.000Z", index / 60, index % 60);
    if index.is_multiple_of(2) {
        serde_json::json!({
            "type": "user",
            "cwd": "/Volumes/work/repo",
            "sessionId": SESSION_ID,
            "message": {"role": "user", "content": text},
            "timestamp": timestamp,
        })
    } else {
        serde_json::json!({
            "type": "assistant",
            "sessionId": SESSION_ID,
            "message": {"role": "assistant", "content": [{"type": "text", "text": text}]},
            "timestamp": timestamp,
        })
    }
}

/// Polish diacritics, ZWJ emoji, combining marks, code blocks and assistant
/// turns beginning with `$ `.
fn rich_turns(count: usize) -> Vec<String> {
    (0..count)
        .map(|index| match index % 6 {
            0 => format!("Zażółć gęślą jaźń — pytanie {index}: czy łódź płynie?"),
            1 => format!("$ cargo fmt --check # krok {index}\nwynik: ok"),
            2 => format!("Rodzina 👨‍👩‍👧‍👦 i flaga 🏳️‍🌈 w turze {index}"),
            3 => format!("```rust\nfn main() {{ println!(\"turn {index}\"); }}\n```\nGotowe."),
            4 => format!("Combining: e\u{301} a\u{308} n\u{303} — tura {index}"),
            _ => format!("$ echo 'assistant shell-looking text {index}'"),
        })
        .collect()
}

struct Page<'a> {
    offset: usize,
    max_chars: Option<usize>,
    full: bool,
    prefix_digest: Option<&'a str>,
}

fn show(home: &TempHome, page: Page<'_>) -> Result<SessionShowPayload, SessionSurfaceError> {
    let aicx_home = home.aicx_home();
    show_session(ShowSessionRequest {
        user_home: home.path(),
        aicx_home: &aicx_home,
        session: SESSION_ID,
        agent: Some("claude"),
        conversation: true,
        user_only: false,
        offset: page.offset,
        max_chars: page.max_chars,
        full: page.full,
        prefix_digest: page.prefix_digest,
    })
}

fn full_markdown(home: &TempHome) -> String {
    let shown = show(
        home,
        Page {
            offset: 0,
            max_chars: None,
            full: true,
            prefix_digest: None,
        },
    )
    .expect("full fetch");
    let conversation = shown.conversation.expect("conversation");
    assert!(!conversation.has_more, "fixture fits one full response");
    assert_eq!(conversation.offset, 0);
    assert!(!conversation.truncated);
    assert_eq!(conversation.returned_chars, conversation.total_chars);
    conversation.markdown
}

/// Page through the whole conversation at `max_chars`, returning the
/// reassembled markdown and the number of pages.
fn reassemble(home: &TempHome, max_chars: usize) -> (String, usize) {
    let mut out = String::new();
    let mut offset = 0usize;
    let mut digest: Option<String> = None;
    let mut pages = 0usize;
    loop {
        let shown = show(
            home,
            Page {
                offset,
                max_chars: Some(max_chars),
                full: false,
                prefix_digest: digest.as_deref(),
            },
        )
        .unwrap_or_else(|error| panic!("page at offset {offset}: {error:?}"));
        let conversation = shown.conversation.expect("conversation");
        pages += 1;
        assert!(!conversation.prefix_changed, "static fixture never drifts");
        assert_eq!(conversation.offset, offset);
        assert_eq!(
            conversation.markdown.chars().count(),
            conversation.returned_chars
        );
        assert!(
            conversation.returned_chars >= 1,
            "offset < total_chars must advance"
        );
        assert!(conversation.returned_chars <= max_chars);
        out.push_str(&conversation.markdown);
        if !conversation.has_more {
            assert!(conversation.next_offset.is_none());
            assert_eq!(
                offset + conversation.returned_chars,
                conversation.total_chars
            );
            break;
        }
        assert_eq!(conversation.page_limit_reason, Some("max_chars"));
        assert!(conversation.truncated);
        offset = conversation.next_offset.expect("next_offset with has_more");
        digest = Some(conversation.prefix_digest);
    }
    (out, pages)
}

#[test]
fn reassembly_at_every_page_size_equals_full_fetch_byte_for_byte() {
    let home = TempHome::new("reassembly");
    home.write_turns(&rich_turns(12));
    let full = full_markdown(&home);
    assert!(
        !full.contains("- messages:"),
        "volatile count header removed"
    );
    for size in [1, 7, 4096, DEFAULT_SESSION_PAGE_CHARS] {
        let (reassembled, pages) = reassemble(&home, size);
        assert_eq!(reassembled.as_bytes(), full.as_bytes(), "page size {size}");
        assert_eq!(
            pages,
            full.chars().count().div_ceil(size),
            "page size {size}"
        );
    }
}

#[test]
fn default_page_is_lossless_for_small_sessions() {
    let home = TempHome::new("default-page");
    home.write_turns(&rich_turns(6));
    let shown = show(
        &home,
        Page {
            offset: 0,
            max_chars: None,
            full: false,
            prefix_digest: None,
        },
    )
    .expect("default page");
    let conversation = shown.conversation.expect("conversation");
    assert!(!conversation.has_more);
    assert!(!conversation.truncated);
    assert!(conversation.page_limit_reason.is_none());
    assert!(conversation.redaction_enabled);
    assert_eq!(conversation.markdown, full_markdown(&home));
}

#[test]
fn unique_marker_appears_exactly_once_in_serialized_payload() {
    let home = TempHome::new("no-bloat");
    let mut turns = rich_turns(6);
    turns[2] = format!("Ten akapit niesie znacznik {UNIQUE_MARKER} tylko raz.");
    home.write_turns(&turns);
    let shown = show(
        &home,
        Page {
            offset: 0,
            max_chars: None,
            full: true,
            prefix_digest: None,
        },
    )
    .expect("full fetch");
    let json = serde_json::to_string(&shown).expect("serialize");
    assert_eq!(
        json.matches(UNIQUE_MARKER).count(),
        1,
        "message bodies must not be duplicated outside markdown"
    );
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(
        value["conversation"].get("messages").is_none(),
        "the duplicated messages body array is gone"
    );
    assert!(value["conversation"]["message_map"].is_array());
}

#[test]
fn single_message_longer_than_max_chars_still_advances() {
    let home = TempHome::new("long-message");
    let long = "ą".repeat(30_000);
    home.write_turns(&[long.clone(), "ok".to_string()]);
    let first = show(
        &home,
        Page {
            offset: 0,
            max_chars: Some(500),
            full: false,
            prefix_digest: None,
        },
    )
    .expect("first page")
    .conversation
    .expect("conversation");
    assert_eq!(first.returned_chars, 500);
    assert!(first.has_more);
    assert!(
        first.markdown.ends_with("ąąą"),
        "500-char opening page should enter the oversized Turn 1 body"
    );
    let second = show(
        &home,
        Page {
            offset: first.next_offset.unwrap(),
            max_chars: Some(DEFAULT_SESSION_PAGE_CHARS),
            full: false,
            prefix_digest: Some(&first.prefix_digest),
        },
    )
    .expect("second page")
    .conversation
    .expect("conversation");
    assert_eq!(second.returned_chars, DEFAULT_SESSION_PAGE_CHARS);
    assert!(second.has_more);
    assert!(second.markdown.chars().all(|ch| ch == 'ą'));
    assert!(!second.prefix_changed);
}

#[test]
fn live_growth_continues_seamlessly() {
    let home = TempHome::new("live-growth");
    let turns = rich_turns(10);
    home.write_turns(&turns[..9]);
    let first = show(
        &home,
        Page {
            offset: 0,
            max_chars: Some(120),
            full: false,
            prefix_digest: None,
        },
    )
    .expect("page 1")
    .conversation
    .expect("conversation");
    assert!(first.has_more);

    home.append_turn(9, &turns[9]);

    let second = show(
        &home,
        Page {
            offset: first.next_offset.unwrap(),
            max_chars: Some(DEFAULT_SESSION_PAGE_CHARS),
            full: false,
            prefix_digest: Some(&first.prefix_digest),
        },
    )
    .expect("page 2")
    .conversation
    .expect("conversation");
    assert!(
        !second.prefix_changed,
        "appending a turn never moves the prefix"
    );
    assert!(!second.restart_required);
    assert!(
        second.total_chars > first.total_chars,
        "total grows with the session"
    );
    assert!(
        second.message_count > first.message_count,
        "the appended turn is projected"
    );
    let stitched = format!("{}{}", first.markdown, second.markdown);
    assert_eq!(stitched, full_markdown(&home));
}

#[test]
fn rewritten_earlier_turn_sets_prefix_changed_with_warning() {
    let home = TempHome::new("prefix-drift");
    let mut turns = rich_turns(10);
    turns[0] = "Krótka pierwsza tura.".to_string();
    home.write_turns(&turns);
    let first = show(
        &home,
        Page {
            offset: 0,
            max_chars: Some(200),
            full: false,
            prefix_digest: None,
        },
    )
    .expect("page 1")
    .conversation
    .expect("conversation");
    assert!(first.has_more);

    turns[0] = "Zmieniona pierwsza tura — inna treść.".to_string();
    home.write_turns(&turns);

    let shown = show(
        &home,
        Page {
            offset: first.next_offset.unwrap(),
            max_chars: Some(200),
            full: false,
            prefix_digest: Some(&first.prefix_digest),
        },
    )
    .expect("page 2 is still served");
    let second = shown.conversation.as_ref().expect("conversation");
    assert!(second.prefix_changed);
    assert!(second.restart_required);
    assert!(second.truncated);
    assert!(
        shown
            .warnings
            .iter()
            .any(|warning| warning.starts_with("prefix_changed") && warning.contains("offset 0")),
        "{:?}",
        shown.warnings
    );
}

#[test]
fn message_map_locates_every_turn_header_with_provenance() {
    let home = TempHome::new("message-map");
    home.write_turns(&rich_turns(12));
    let shown = show(
        &home,
        Page {
            offset: 0,
            max_chars: None,
            full: true,
            prefix_digest: None,
        },
    )
    .expect("full fetch");
    let conversation = shown.conversation.expect("conversation");
    let chars: Vec<char> = conversation.markdown.chars().collect();
    assert_eq!(conversation.message_map.len(), conversation.message_count);
    let mut previous_end = 0usize;
    for (position, entry) in conversation.message_map.iter().enumerate() {
        assert_eq!(entry.index, position);
        assert!(
            entry.char_start >= previous_end,
            "spans are ordered and disjoint"
        );
        let block: String = chars[entry.char_start..entry.char_start + entry.char_len]
            .iter()
            .collect();
        assert!(
            block.starts_with("**["),
            "span starts at a turn header: {block:?}"
        );
        assert!(
            block.contains(&format!("{}:**", entry.role)),
            "header names the role: {block:?}"
        );
        previous_end = entry.char_start + entry.char_len;
    }
    assert_eq!(
        previous_end, conversation.total_chars,
        "last block ends the markdown"
    );

    // A middle page only maps the messages its window intersects. The
    // digest of the prefix up to message 3 comes from an honest first page.
    let third = &conversation.message_map[3];
    let prefix = show(
        &home,
        Page {
            offset: 0,
            max_chars: Some(third.char_start),
            full: false,
            prefix_digest: None,
        },
    )
    .expect("prefix page")
    .conversation
    .expect("conversation");
    let page = show(
        &home,
        Page {
            offset: third.char_start,
            max_chars: Some(third.char_len),
            full: false,
            prefix_digest: Some(&prefix.prefix_digest),
        },
    )
    .expect("middle page")
    .conversation
    .expect("conversation");
    assert_eq!(page.message_map.len(), 1);
    assert_eq!(page.message_map[0].index, 3);
}

#[test]
fn offset_at_end_is_an_empty_final_page() {
    let home = TempHome::new("offset-end");
    home.write_turns(&rich_turns(4));
    let full = show(
        &home,
        Page {
            offset: 0,
            max_chars: None,
            full: true,
            prefix_digest: None,
        },
    )
    .unwrap()
    .conversation
    .unwrap();
    let end = show(
        &home,
        Page {
            offset: full.total_chars,
            max_chars: None,
            full: false,
            prefix_digest: Some(&full.prefix_digest),
        },
    )
    .unwrap()
    .conversation
    .unwrap();
    assert_eq!(end.returned_chars, 0);
    assert!(end.markdown.is_empty());
    assert!(!end.has_more);
    assert!(end.next_offset.is_none());
    assert!(end.message_map.is_empty());
    assert!(!end.prefix_changed);
}

fn expect_invalid(result: Result<SessionShowPayload, SessionSurfaceError>, kind: &str) {
    match result {
        Err(SessionSurfaceError::InvalidParams { payload, .. }) => {
            assert_eq!(payload["error"], kind, "{payload}");
        }
        other => panic!("expected invalid_params `{kind}`, got {other:?}"),
    }
}

#[test]
fn conflicting_parameters_fail_closed() {
    let home = TempHome::new("conflicts");
    home.write_turns(&rich_turns(4));
    let any_digest = "0".repeat(32);

    expect_invalid(
        show(
            &home,
            Page {
                offset: 10,
                max_chars: None,
                full: true,
                prefix_digest: None,
            },
        ),
        "conflicting_page_params",
    );
    expect_invalid(
        show(
            &home,
            Page {
                offset: 0,
                max_chars: Some(0),
                full: false,
                prefix_digest: None,
            },
        ),
        "invalid_max_chars",
    );
    expect_invalid(
        show(
            &home,
            Page {
                offset: 5,
                max_chars: None,
                full: false,
                prefix_digest: None,
            },
        ),
        "prefix_digest_required",
    );
    expect_invalid(
        show(
            &home,
            Page {
                offset: 5,
                max_chars: None,
                full: false,
                prefix_digest: Some("not-a-digest"),
            },
        ),
        "invalid_prefix_digest",
    );
    let error = show(
        &home,
        Page {
            offset: 10_000_000,
            max_chars: None,
            full: false,
            prefix_digest: Some(&any_digest),
        },
    )
    .expect_err("offset beyond end");
    let SessionSurfaceError::InvalidParams { payload, .. } = error else {
        panic!("expected invalid params");
    };
    assert_eq!(payload["error"], "offset_out_of_range", "{payload}");
    assert!(
        payload["total_chars"]
            .as_u64()
            .is_some_and(|total| total > 0)
    );

    // Paging parameters without the conversation fail closed too.
    let aicx_home = home.aicx_home();
    expect_invalid(
        show_session(ShowSessionRequest {
            user_home: home.path(),
            aicx_home: &aicx_home,
            session: SESSION_ID,
            agent: Some("claude"),
            conversation: false,
            user_only: false,
            offset: 0,
            max_chars: Some(10),
            full: false,
            prefix_digest: None,
        }),
        "conflicting_page_params",
    );
}
