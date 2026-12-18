fn decision_keywords_folded() -> &'static [&'static str] {
    crate::parser::intent_phrases::phrases()
        .folded()
        .decision_output
}

fn decision_keywords_case_sensitive() -> &'static [&'static str] {
    crate::parser::intent_phrases::phrases().decision_output_case_sensitive
}

pub(crate) fn is_decision_message(message: &str) -> bool {
    let folded = crate::sanitize::fold_diacritics(message);
    decision_keywords_folded()
        .iter()
        .any(|kw| folded.contains(kw))
        || decision_keywords_case_sensitive()
            .iter()
            .any(|kw| message.contains(kw))
}
