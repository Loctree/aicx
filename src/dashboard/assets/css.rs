//! Shared dashboard CSS.

pub(crate) const DASHBOARD_CSS: &str = r#"
/* Continuity uses the dashboard's existing type, controls and colors. */
.continuity-panel[hidden], #ctx-layout[hidden] { display: none; }
.continuity-panel { padding: 24px; overflow-y: auto; width: 100%; min-width: 0; }
.continuity-form { display: flex; flex-wrap: wrap; align-items: end; gap: 12px; margin: 20px 0; }
.continuity-form label { display: flex; flex-direction: column; gap: 6px; font-size: 13px; }
.continuity-form input { padding: 8px; min-width: 0; color: var(--text); background: var(--panel); border: 1px solid var(--line); border-radius: 6px; font: inherit; }
.continuity-panel button { padding: 8px 14px; color: var(--text); background: var(--panel); border: 1px solid var(--line); border-radius: 999px; font: inherit; cursor: pointer; }
.continuity-panel button:hover, .continuity-meter a:hover { border-color: var(--accent); }
.continuity-panel button:disabled { opacity: .6; cursor: wait; }
.continuity-form input[type=number] { width: 85px; }
.continuity-form .continuity-fit { flex-direction: row; align-items: center; padding: 8px 0; }
.continuity-command { white-space: pre-wrap; overflow-wrap: anywhere; padding: 14px; border: 1px solid var(--line); border-radius: 8px; font-family: var(--font-mono); }
.continuity-meter { display: flex; flex-wrap: wrap; gap: 8px; margin: 20px 0; }
.continuity-meter a { color: inherit; border: 1px solid var(--line); border-radius: 16px; padding: 5px 10px; font-size: 12px; text-decoration: none; }
.continuity-section { border-top: 1px solid var(--line); padding: 16px 0; overflow-wrap: anywhere; }
.continuity-section h3 { font-size: 13px; opacity: .7; }
#ctx-continuity-status { white-space: pre-wrap; }
:root {
  color-scheme: dark;
  --bg: #0e0e0e;
  --panel: #161616;
  --panel-2: #1e1e1e;
  --line: rgba(255, 255, 255, 0.16);
  --text: #f5f1e7;
  --muted: rgba(245, 241, 231, 0.64);
  --accent: #3d7a72;
  --accent-2: #3d7a72;
  --danger: #b86a5c;
  --font-display: "Instrument Serif", "Iowan Old Style", Palatino, Georgia, serif;
  --font-body: Inter, system-ui, sans-serif;
  --font-mono: "JetBrains Mono", ui-monospace, monospace;
}

* { box-sizing: border-box; }
html, body { height: 100%; }
body {
  margin: 0;
  overflow: hidden;
  font-family: var(--font-body);
  background: var(--bg);
  color: var(--text);
  line-height: 1.5;
}

.app-shell {
  height: 100vh;
  height: 100dvh;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  margin: 0;
  padding: 0;
}

.app-header {
  position: sticky;
  top: 0;
  z-index: 30;
  flex: 0 0 auto;
  display: flex;
  justify-content: space-between;
  gap: 16px;
  align-items: center;
  width: 100%;
  padding: 12px 18px;
  background: var(--bg);
  border-bottom: 1px solid var(--line);
}

.brand-lockup {
  display: flex;
  align-items: center;
  gap: 16px;
  min-width: 0;
}

.brand-pair {
  display: flex;
  align-items: center;
  gap: 0.55rem;
}

.brand-word {
  font-family: var(--font-display);
  font-weight: 400;
  font-size: 1.35rem;
  line-height: 1;
  letter-spacing: 0.04em;
  color: var(--text);
}

.brand-mark,
#aicx-mark {
  display: block;
  flex: none;
  width: 28px;
  height: 28px;
  margin: 0;
  color: var(--text);
  background: transparent;
}

.app-header h1,
.detail-head h2 {
  font-family: var(--font-display);
  font-weight: 400;
}

.meta {
  margin: 4px 0 0;
  color: var(--muted);
  font-size: 0.9rem;
}

.header-stats {
  display: grid;
  grid-template-columns: repeat(3, minmax(90px, 1fr));
  gap: 8px;
}

.stat {
  border: 1px solid var(--line);
  background: var(--panel);
  border-radius: 10px;
  padding: 8px 10px;
  text-align: right;
}

.stat strong {
  display: block;
  font-size: 1.1rem;
}

.stat span {
  color: var(--muted);
  font-size: 0.75rem;
  text-transform: uppercase;
  letter-spacing: 0.04em;
}

.controls {
  display: flex;
  flex-direction: column;
  gap: 8px;
  margin-bottom: 12px;
}

.search-row {
  display: flex;
  gap: 10px;
  align-items: center;
}

.search-row input[type="search"] {
  flex: 1;
  min-width: 0;
}

.filter-row {
  display: grid;
  grid-template-columns: repeat(3, 1fr);
  gap: 10px;
}

.live-toggle {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 6px;
  cursor: pointer;
  font-size: 0.84rem;
  color: var(--text);
  white-space: nowrap;
  user-select: none;
  box-sizing: border-box;
  height: 2.25rem;
  padding: 0 0.75rem;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: transparent;
  flex-shrink: 0;
}

.time-row {
  display: flex;
  gap: 6px;
  align-items: center;
}

.time-btn,
.regen-btn,
.studio-card button {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  box-sizing: border-box;
  height: 2.25rem;
  margin: 0;
  padding: 0 0.75rem;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: transparent;
  color: var(--text);
  font-family: inherit;
  font-size: 0.84rem;
  font-weight: 400;
  line-height: 1;
  cursor: pointer;
}

.time-btn {
  flex: 1 1 0;
  min-width: 0;
}

.time-btn:hover,
.regen-btn:hover,
.studio-card button:hover,
.live-toggle:hover {
  border-color: var(--accent);
}

.time-btn.active {
  border-color: var(--accent);
  color: var(--text);
  font-weight: 600;
}

.live-toggle input:checked + span {
  color: var(--accent);
  font-weight: 600;
}

.controls input[type="search"],
.controls select {
  width: 100%;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--panel);
  color: var(--text);
  padding: 14px 16px;
  font-size: 1.05rem;
  min-height: 48px;
  transition: border-color 160ms ease;
}

.controls input[type="search"]:focus,
.controls select:focus {
  outline: none;
  border-color: var(--accent);
  box-shadow: 0 0 0 2px rgba(61, 122, 114, 0.45);
}

.layout {
  flex: 1 1 auto;
  min-height: 0;
  display: grid;
  grid-template-columns: minmax(250px, 0.95fr) 6px minmax(300px, 1.45fr);
  grid-template-rows: minmax(0, 1fr);
  gap: 0;
  align-items: stretch;
}

.main-column {
  min-width: 0;
  min-height: 0;
  overflow: auto;
  padding: 12px 14px 18px;
}

.resize-handle {
  width: 6px;
  cursor: col-resize;
  position: relative;
  z-index: 10;
  background: transparent;
  transition: background 0.15s;
}

.resize-handle::after {
  content: '';
  position: absolute;
  top: 50%;
  left: 50%;
  transform: translate(-50%, -50%);
  width: 2px;
  height: 48px;
  border-radius: 2px;
  background: var(--line);
  transition: background 0.15s, height 0.15s;
}

.resize-handle:hover,
.resize-handle.dragging {
  background: rgba(61, 122, 114, 0.16);
}

.resize-handle:hover::after,
.resize-handle.dragging::after {
  background: var(--accent);
  height: 72px;
}

.list-pane,
.detail-pane {
  border: 1px solid var(--line);
  border-radius: 12px;
  background: var(--panel);
  overflow: hidden;
  min-width: 0;
}

.list-pane {
  position: sticky;
  top: 0;
  align-self: stretch;
  height: 100%;
  min-height: 0;
  display: flex;
  flex-direction: column;
  margin: 12px 0 12px 14px;
  overflow: hidden;
}

.summary {
  flex: 0 0 auto;
  padding: 12px 14px;
  color: var(--muted);
  border-bottom: 1px solid var(--line);
}

.result-list {
  flex: 1 1 auto;
  min-height: 0;
  overflow: auto;
}

.result-item {
  width: 100%;
  text-align: left;
  border: 0;
  border-bottom: 1px solid rgba(255, 255, 255, 0.04);
  background: transparent;
  color: inherit;
  padding: 11px 13px;
  cursor: pointer;
  transition: background 0.12s;
}

.result-item:hover {
  background: rgba(61, 122, 114, 0.12);
}

.result-item.active {
  background: rgba(61, 122, 114, 0.2);
}

.result-top {
  display: flex;
  gap: 6px;
  flex-wrap: wrap;
}

.badge {
  border: 1px solid var(--line);
  border-radius: 999px;
  padding: 2px 8px;
  font-size: 0.72rem;
  color: var(--muted);
}

.result-name {
  margin-top: 6px;
  font-size: 0.88rem;
}

.result-preview {
  margin-top: 6px;
  color: var(--muted);
  font-size: 0.8rem;
  line-height: 1.35;
  white-space: pre-wrap;
}

.detail-pane {
  display: flex;
  flex-direction: column;
  margin: 0;
}

.detail-head {
  display: flex;
  justify-content: space-between;
  gap: 10px;
  align-items: flex-start;
  padding: 13px 14px;
  border-bottom: 1px solid var(--line);
}

.detail-head h2 {
  margin: 0;
  font-size: 1.35rem;
  letter-spacing: 0.02em;
}

.detail-meta {
  margin: 5px 0 0;
  color: var(--muted);
  font-size: 0.86rem;
}

.detail-actions {
  display: flex;
  gap: 6px;
}

.detail-head button,
.detail-actions button {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: 1 1 0;
  box-sizing: border-box;
  height: 2.25rem;
  margin: 0;
  padding: 0 0.75rem;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: transparent;
  color: var(--text);
  font-family: inherit;
  font-size: 0.84rem;
  font-weight: 400;
  line-height: 1;
  white-space: nowrap;
  cursor: pointer;
}

.detail-head button:hover,
.detail-actions button:hover {
  border-color: var(--accent);
}

.detail-path,
.detail-preview {
  padding: 0 14px;
  margin: 10px 0 0;
  color: var(--muted);
  font-size: 0.86rem;
}

.detail-preview {
  color: var(--text);
}

.detail-content {
  margin: 10px 14px 12px;
  border: 1px solid var(--line);
  background: #0e0e0e;
  border-radius: 10px;
  padding: 12px;
  overflow: auto;
  white-space: pre-wrap;
  line-height: 1.35;
  font-size: 0.86rem;
  flex: 1;
  min-height: 280px;
}

mark.hl {
  background: #facc15;
  color: #0e0e0e;
  border-radius: 2px;
  padding: 0 2px;
  font-style: normal;
}

mark.hl-fuzzy {
  background: #fb923c;
  color: #0e0e0e;
  border-radius: 2px;
  padding: 0 2px;
  font-style: normal;
}

.assumptions {
  margin: 0 14px 14px;
  color: var(--muted);
}

.assumptions ul {
  margin: 8px 0 0;
  padding-left: 18px;
}

.empty {
  padding: 22px 16px;
  color: var(--text);
  font-size: 0.98rem;
  line-height: 1.45;
}

/* Human Bearer login overlay (server-mode only; static dashboard has no /api/* gate) */
.aicx-auth-overlay {
  position: fixed;
  inset: 0;
  z-index: 10000;
  display: none;
  align-items: center;
  justify-content: center;
  background: rgba(14, 14, 14, 0.82);
  padding: 18px;
}
.aicx-auth-card {
  width: min(420px, 100%);
  background: var(--panel);
  border: 1px solid var(--line);
  border-radius: 12px;
  padding: 28px 24px;
  box-shadow: 0 18px 50px rgba(0, 0, 0, 0.45);
}
.aicx-auth-card h2 {
  margin: 0 0 10px;
  font-size: 1.2rem;
  color: var(--accent);
}
.aicx-auth-card p {
  margin: 0 0 16px;
  color: var(--muted);
  font-size: 0.9rem;
  line-height: 1.45;
}
.aicx-auth-card code {
  color: var(--accent-2);
  font-size: 0.85em;
}
.aicx-auth-err {
  color: #f87171;
  font-size: 0.85rem;
  margin: 0 0 12px;
}
.aicx-auth-card input[type="password"] {
  width: 100%;
  padding: 10px 12px;
  margin: 0 0 12px;
  border-radius: 8px;
  border: 1px solid var(--line);
  background: var(--panel-2);
  color: var(--text);
  font-size: 0.95rem;
}
.aicx-auth-card button[type="submit"] {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 100%;
  height: 2.25rem;
  padding: 0 0.75rem;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: transparent;
  color: var(--text);
  font-weight: 400;
  cursor: pointer;
}
.aicx-auth-card button[type="submit"]:hover {
  border-color: var(--accent);
}
.aicx-auth-card button[type="submit"]:disabled {
  opacity: 0.6;
  cursor: wait;
}

.studio { display: grid; gap: 12px; margin: 0 0 16px; }
.studio-card { border: 1px solid var(--line); background: var(--panel); border-radius: 14px; padding: 16px; }
.studio-card summary { min-height: 44px; cursor: pointer; }
#ctx-onboarding-phrases, #ctx-phrases { width: 100%; margin: 8px 0; background: var(--bg); color: var(--text); border: 1px solid var(--line); border-radius: 10px; font-family: var(--font-mono); font-size: 0.85rem; line-height: 1.45; }
#ctx-index { border-color: var(--accent); }

@media (max-width: 1020px) {
  .filter-row {
    grid-template-columns: 1fr;
  }

  .layout {
    grid-template-columns: 1fr !important;
    min-height: 0;
    overflow: auto;
  }

  .resize-handle {
    display: none;
  }

  .list-pane {
    position: sticky;
    top: 0;
    height: auto;
    max-height: 50vh;
    margin: 12px;
  }

  .main-column {
    height: auto;
    overflow: visible;
  }

  .detail-pane {
    margin: 0;
  }

  .result-list {
    max-height: 360px;
  }

  .detail-content {
    min-height: 220px;
  }
}

/* Report shell: fixed left rail, one search at its top, main column scrolls
   the session list and the opened session on their own. */
.sr {
  position: absolute;
  width: 1px;
  height: 1px;
  padding: 0;
  margin: -1px;
  overflow: hidden;
  clip: rect(0, 0, 0, 0);
  white-space: nowrap;
  border: 0;
}

.server-dash .app-shell {
  display: grid;
  grid-template-columns: 280px minmax(0, 1fr);
  grid-template-rows: minmax(0, 1fr);
}

.rail {
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
  gap: 10px;
  padding: 16px 14px 12px;
  background: var(--panel);
  border-right: 1px solid var(--line);
  overflow: hidden;
}

.rail-brand {
  display: flex;
  align-items: center;
  gap: 0.55rem;
  flex: 0 0 auto;
}

.rail-search {
  flex: 0 0 auto;
  display: flex;
  flex-direction: column;
  gap: 8px;
  margin: 0;
}

.rail-search input[type="search"] {
  width: 100%;
  height: 2.75rem;
  padding: 0 12px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--bg);
  color: var(--text);
  font: inherit;
  font-size: 1rem;
}

.rail-search input[type="search"]:focus {
  outline: none;
  border-color: var(--accent);
  box-shadow: 0 0 0 2px rgba(61, 122, 114, 0.45);
}

.rail-search-tools {
  display: flex;
  align-items: center;
  gap: 8px;
}

.rail-nav {
  flex: 0 0 auto;
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.rail-nav-item {
  width: 100%;
  text-align: left;
  border: 0;
  background: transparent;
  color: var(--muted);
  font: inherit;
  font-size: 0.92rem;
  padding: 8px 8px;
  border-radius: 8px;
  cursor: pointer;
}

.rail-nav-item.active,
.rail-nav-item:hover {
  color: var(--text);
  background: rgba(255, 255, 255, 0.04);
}

.rail-scroll {
  flex: 1 1 auto;
  min-height: 0;
  overflow: auto;
  display: flex;
  flex-direction: column;
  gap: 12px;
  padding-right: 2px;
}

.rail-filters {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.rail-filters select,
.server-dash .sort-select {
  width: 100%;
  background: var(--bg);
  border: 1px solid var(--line);
  color: var(--text);
  border-radius: 8px;
  padding: 8px 10px;
  font-size: 0.84rem;
}

.stage {
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.stage-top {
  flex: 0 0 auto;
  display: flex;
  justify-content: space-between;
  align-items: flex-start;
  gap: 16px;
  padding: 16px 18px 0;
}

.eyebrow {
  margin: 0;
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 0.72rem;
  letter-spacing: 0.14em;
  text-transform: uppercase;
}

.stage-title {
  margin: 4px 0 0;
  font-family: var(--font-display);
  font-size: clamp(1.4rem, 2vw, 1.9rem);
  font-weight: 400;
  letter-spacing: -0.02em;
  line-height: 1.15;
}

.summary-row {
  flex: 0 0 auto;
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 10px;
  padding: 14px 18px 0;
}

.summary-card {
  border: 1px solid var(--line);
  border-radius: 12px;
  background: var(--panel);
  padding: 12px 14px;
}

.summary-card strong {
  display: block;
  font-family: var(--font-display);
  font-size: 1.8rem;
  font-weight: 400;
  line-height: 1.1;
}

.summary-card span,
.stat span {
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 0.68rem;
  letter-spacing: 0.12em;
  text-transform: uppercase;
}

.server-dash .header-stats {
  grid-template-columns: repeat(3, minmax(72px, auto));
}

.server-dash .stat {
  border: 0;
  background: transparent;
  border-radius: 0;
  padding: 0 0 0 12px;
  text-align: right;
}

.server-dash .main-body {
  flex: 1 1 auto;
  min-height: 0;
  display: flex;
  overflow: hidden;
  padding: 12px 14px 14px;
}

.server-dash .layout {
  flex: 1 1 auto;
  height: 100%;
  min-height: 0;
}

.server-dash .list-pane {
  margin: 0;
  height: 100%;
}

.server-dash .detail-pane {
  min-height: 0;
  height: 100%;
  overflow: hidden;
  display: flex;
  flex-direction: column;
}

.server-dash .detail-content {
  min-height: 0;
  overflow: auto;
}

.server-dash .studio {
  margin: 0;
}

.result-where {
  margin-top: 6px;
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 0.72rem;
  line-height: 1.35;
  word-break: break-all;
}

.result-name {
  font-size: 0.98rem;
  line-height: 1.35;
}

@media (max-width: 1020px) {
  .server-dash .layout {
    grid-template-columns: minmax(220px, 0.9fr) 6px minmax(240px, 1.1fr) !important;
    overflow: hidden;
  }

  .server-dash .list-pane,
  .server-dash .result-list,
  .server-dash .detail-content {
    max-height: none;
    height: auto;
  }

  .server-dash .list-pane {
    height: 100%;
    position: static;
  }
}

@media (max-width: 860px) {
  .server-dash .app-shell {
    grid-template-columns: 1fr;
    grid-template-rows: auto minmax(0, 1fr);
  }

  .rail {
    max-height: 42vh;
  }

  .summary-row {
    grid-template-columns: 1fr;
  }
}
/* Full-stage setup shares the corpus studio's ink, bone and green palette. */
.onboarding-studio[hidden], .onboarding-studio [hidden] { display: none; }
.onboarding-studio { width: 100%; min-width: 0; min-height: 0; display: flex; flex-direction: column; gap: 16px; padding: 16px 18px; }
.setup-view .stage-top, .setup-view .summary-row,
.setup-view .rail-scroll, .setup-view .rail > .studio-index { display: none; }
.setup-hint { margin: 0; font-size: .84rem; color: var(--muted); }
.setup-hint a { float: right; color: var(--accent-2); }
.rail > .studio-index { flex: none; padding: 10px 12px; }
.rail > .studio-index .meta { max-height: 6rem; overflow: auto; font-size: .82rem; }
.rail > .studio-index .meta:empty { display: none; }
@media (max-width: 860px), (max-height: 580px) {
  .rail:has(> .studio-index) { overflow-y: auto; }
  .rail:has(> .studio-index) .rail-scroll { flex: none; }
}
.ob-welcome button { float: right; }
.ob-welcome h1 { font: 400 clamp(1.65rem, 3vw, 2.6rem)/1.12 var(--font-display); margin: 0; }
.ob-welcome p { color: var(--muted); margin: 6px 0 0; }
.ob-tabs { display: grid; grid-template-columns: repeat(5, minmax(0, 1fr)); gap: 8px; }
.onboarding-studio .ob-tabs button { border-radius: 10px; text-align: left; padding: 12px; font-weight: 600; }
.ob-tabs .ob-status { display: table; margin-top: 6px; }
.ob-tabs button[aria-selected=true] { border-color: var(--accent); box-shadow: inset 0 -3px var(--accent); }
.ob-nav { margin-top: auto; display: flex; justify-content: space-between; align-items: center; }
.ob-pillar-card { min-width: 0; overflow-y: auto; padding: 18px; background: var(--panel); border: 1px solid var(--line); border-radius: 14px; overflow-wrap: anywhere; }
.ob-pillar-card summary, #ctx-ob-summary a { cursor: pointer; color: var(--accent); }
.ob-pillar-card details { margin: 12px 0; }
.ob-client-list { display: grid; grid-template-columns: repeat(auto-fit, minmax(280px, 1fr)); gap: 8px; }
.ob-client-list .ob-check, .onboarding-studio .ob-fields label { margin: 0; }
.ob-client-list small { display: block; }
.ob-pillar-card h2 { margin: 8px 0 12px; font: 400 1.6rem/1.2 var(--font-display); }
.ob-pillar-card p { margin: 10px 0; }
.ob-pillar-card code { font-family: var(--font-mono); font-size: .82em; overflow-wrap: anywhere; }
.ob-fields { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 12px; margin: 16px 0; }
.onboarding-studio label { display: flex; flex-direction: column; gap: 6px; margin: 12px 0; font-size: .86rem; }
.onboarding-studio input, .onboarding-studio select, .onboarding-studio textarea { width: 100%; min-width: 0; padding: 10px; color: var(--text); background: var(--bg); border: 1px solid var(--line); border-radius: 8px; font: inherit; }
.onboarding-studio textarea { resize: vertical; font-family: var(--font-mono); line-height: 1.5; }
.onboarding-studio button { max-width: 100%; padding: 9px 16px; color: var(--text); background: var(--panel-2); border: 1px solid var(--line); border-radius: 999px; font: inherit; font-size: .86rem; cursor: pointer; }
.onboarding-studio button:hover { border-color: var(--accent); }
.onboarding-studio button:disabled { opacity: .55; cursor: default; }
.onboarding-studio :is(input, select, textarea, button):focus-visible { outline: 2px solid var(--accent); outline-offset: 3px; }
.onboarding-studio .ob-primary { background: var(--accent); color: #fff; border-color: var(--accent); font-weight: 600; }
.onboarding-studio .ob-check { flex-direction: row; align-items: start; }
.onboarding-studio input[type=checkbox] { width: auto; margin-top: 4px; accent-color: var(--accent); flex: 0 0 auto; }
.ob-status { display: inline-block; padding: 2px 8px; border: 1px solid var(--line); border-radius: 999px; color: var(--muted); font: 500 .72rem/1.5 var(--font-body); }
.ob-status[data-tone=ready] { color: var(--text); border-color: var(--accent); background: rgba(61, 122, 114, .2); }
.ob-status[data-tone=attention] { color: var(--text); border-color: var(--danger); background: rgba(184, 106, 92, .12); }
.rail-nav-item .ob-status { float: right; }
.ob-source-list { list-style: none; padding: 0; display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 10px; }
.ob-source-list li, .ob-client-list > label { border: 1px solid var(--line); padding: 12px; border-radius: 8px; }
.ob-source-list details { margin: 6px 0 0; font-size: .85rem; }
#ctx-index-status { overflow-wrap: anywhere; }
.ob-source-list strong, .ob-source-list code { display: block; }
.ob-source-list code { margin-top: 6px; color: var(--muted); }
.ob-sample-list { padding: 0; list-style: none; max-height: 260px; overflow-y: auto; }
.ob-sample-list li { white-space: pre-wrap; overflow-wrap: anywhere; border-left: 2px solid var(--accent); margin: 10px 0; padding: 8px 12px; background: var(--bg); }
.ob-sample-list small { display: block; color: var(--muted); margin-top: 5px; }
.ob-chips { display: flex; flex-wrap: wrap; gap: 8px; margin: 14px 0; }
.onboarding-studio .ob-chip { border-color: var(--accent); text-align: left; white-space: normal; }
.ob-counts { display: flex; flex-wrap: wrap; gap: 20px; }
.ob-counts strong { font: 400 2rem var(--font-display); margin-right: 6px; }
#ctx-ob-progress { display: block; width: 100%; margin-top: 18px; accent-color: var(--accent); }
#ctx-ob-progress[hidden] { display: none; }
@media (max-width: 1150px) {
  .ob-tabs { grid-template-columns: repeat(5, minmax(130px, 1fr)); overflow-x: auto; flex-shrink: 0; }
  .ob-fields { grid-template-columns: minmax(0, 1fr); }
}
@media (max-width: 860px) {
  .ob-pillar-card { padding: 16px; }
  .ob-source-list { grid-template-columns: minmax(0, 1fr); }
  .setup-view .rail { max-height: none; }
  .setup-view .rail-nav { flex-direction: row; flex-wrap: wrap; }
  .setup-view .rail-nav-item { width: auto; flex: 1 1 auto; font-size: .84rem; }
}
"#;
