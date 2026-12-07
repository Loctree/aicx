use crate::intents::{self, IntentDisplayFilters, IntentRecord, IntentSortOrder};
use crate::sanitize;

#[derive(Debug)]
pub struct IntentsScreen {
    pub records: Vec<IntentRecord>,
    pub visible: Vec<IntentRecord>,
    pub selected: usize,
    pub query: String,
    pub project: Option<String>,
    pub agent: Option<String>,
    pub hours: u64,
    pub preview: String,
    pub status: String,
}

impl IntentsScreen {
    pub fn load(project: Option<String>, hours: u64, agent: Option<String>) -> Self {
        if project.as_deref().is_none_or(str::is_empty) {
            return Self {
                records: Vec::new(),
                visible: Vec::new(),
                selected: 0,
                query: String::new(),
                project,
                agent,
                hours,
                preview: String::new(),
                status: "select an exact catalog project with p".to_string(),
            };
        }
        let project_filter = project.clone().unwrap_or_default();
        let config = intents::IntentsConfig {
            project: project_filter.clone(),
            hours,
            strict: false,
            min_confidence: None,
            kind_filter: None,
            frame_kind: None,
            live: intents::IntentsConfig::auto_live(hours),
        };

        match intents::extract_intents(&config) {
            Ok(mut records) => {
                for record in &mut records {
                    record.summary = crate::redact::redact_secrets(&record.summary);
                    if let Some(context) = &mut record.context {
                        *context = crate::redact::redact_secrets(context);
                    }
                }
                let mut screen = Self {
                    records,
                    visible: Vec::new(),
                    selected: 0,
                    query: String::new(),
                    project,
                    agent,
                    hours,
                    preview: String::new(),
                    status: String::new(),
                };
                screen.apply_filters();
                screen.status = format!(
                    "{} intents loaded for project filter '{}'",
                    screen.visible.len(),
                    if project_filter.is_empty() {
                        "(all catalog projects)"
                    } else {
                        &project_filter
                    }
                );
                screen
            }
            Err(error) => Self {
                records: Vec::new(),
                visible: Vec::new(),
                selected: 0,
                query: String::new(),
                project,
                agent,
                hours,
                preview: String::new(),
                status: format!("intent load failed: {error}"),
            },
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        self.selected = super::move_index(self.selected, self.visible.len(), delta);
    }

    pub fn apply_query(&mut self, query: String) {
        self.query = query.trim().to_string();
        self.apply_filters();
    }

    pub fn open_selected(&mut self) {
        let Some(record) = self.visible.get(self.selected) else {
            self.preview = "No intent selected.".to_string();
            return;
        };
        self.preview =
            match sanitize::read_to_string_validated(std::path::Path::new(&record.source_chunk)) {
                Ok(raw) => crate::redact::redact_secrets(&raw)
                    .lines()
                    .take(80)
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(error) => format!("Failed to open {}: {error}", record.source_chunk),
            };
    }

    pub fn selected_preview(&self) -> String {
        if !self.preview.is_empty() {
            return crate::redact::redact_secrets(&self.preview);
        }
        let preview = self
            .visible
            .get(self.selected)
            .map(|record| {
                let voice_marker = if record.source.as_deref() == Some("voice_transcript") {
                    " [voice]"
                } else {
                    ""
                };
                format!(
                    "{} | {} | {}{}\n{}\n\nsource: {}",
                    record.date,
                    record.agent,
                    record.kind.heading(),
                    voice_marker,
                    record.summary,
                    record.source_chunk
                )
            })
            .unwrap_or_else(|| "No intents visible.".to_string());
        crate::redact::redact_secrets(&preview)
    }

    pub fn cycle_project_filter(&mut self) {
        self.project = super::cycle_catalog_project(self.project.as_deref());
        *self = Self::load(self.project.clone(), self.hours, self.agent.clone());
    }

    pub fn cycle_agent_filter(&mut self) {
        self.agent = super::cycle_catalog_agent(self.agent.as_deref());
        self.apply_filters();
    }

    pub fn cycle_hours(&mut self) {
        self.hours = match self.hours {
            48 => 168,
            168 => 720,
            _ => 48,
        };
        *self = Self::load(self.project.clone(), self.hours, self.agent.clone());
    }

    fn apply_filters(&mut self) {
        let filters = IntentDisplayFilters {
            agent: self.agent.clone(),
            sort: Some(IntentSortOrder::Newest),
            limit: Some(200),
            ..IntentDisplayFilters::default()
        };
        let mut visible = intents::apply_display_filters(self.records.clone(), &filters);
        if !self.query.is_empty() {
            let needle = self.query.to_ascii_lowercase();
            visible.retain(|record| {
                format!(
                    "{} {} {} {} {}",
                    record.summary,
                    record.context.clone().unwrap_or_default(),
                    record.agent,
                    record.project,
                    record.source_chunk
                )
                .to_ascii_lowercase()
                .contains(&needle)
            });
        }
        self.visible = visible;
        self.selected = 0;
        self.preview.clear();
        self.status = format!("{} intents visible", self.visible.len());
    }
}
