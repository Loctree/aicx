# Jak porównać wyniki ekstrakcji

Interfejs `AgentLaneDistiller` opisuje sposób, w jaki parser danego agenta
wybiera sygnały z segmentu rozmowy. Uruchom `cargo test -p aicx --test tb_oracle_harness`
w katalogu projektu, aby sprawdzić pola wspólne z pakietami referencyjnymi TB.

## Mapowanie pól TB→aicx

| TB (`index_payload.v1` / `human.md`) | aicx (`src/extraction/distill`) | Uwagi |
|---|---|---|
| `decision_candidates[]` | `SegmentDistillate::decision_candidates: Vec<DecisionCandidate>` | Kandydat, nie werdykt; `kind` to passthrough słownika TB. |
| `gates[]` | `SegmentDistillate::gates: Vec<GateObservation>` | `GateOutcome::Unknown` ≠ pass; werdykt czytany z substratu, nie zgadywany. |
| `open_questions[]` (`{kind, text, evidence_locator}`) | `SegmentDistillate::open_questions: Vec<OpenQuestion>` | Kształt itemu 1:1 z rekordu TB. |
| `human.md` „Handoff Signals" (`signal:`) | `SegmentDistillate::handoff_signals: Vec<HandoffSignal>` | Typowo ostatni `assistant_final` segmentu. |
| `agent_outcome` (`complete/partial/failed/unknown`) | `LaneOutcome::agent_outcome: AgentOutcome` | Default `Unknown` — upgrade tylko z dowodu. |
| `ending` (np. `interrupted`) | `LaneOutcome::ending: Option<String>` | Passthrough słownika TB (tail observation). |
| `evidence_locator` (`{segment_id, turn_idx}`) | `EvidenceLocator { segment_id, turn_idx, timestamp }` | Każde roszczenie destylatu ma lokator do substratu. |
| `segment_id` | `SegmentDistillate::segment_id` (`Segment::segment_id`) | |
| `agent` | `SegmentDistillate::agent: AgentKind` | Parserowy `AgentKind`, nie catalogowy. |
| — | `SegmentDistillate::scope_status` | Kopiowany z `Segment`, nigdy przeliczany w destylacie. |
| `schema` | `SegmentDistillate::schema = aicx.distill.segment_distillate.v1` | |

## Reguła append-only

Dodając obsługę kolejnego agenta, dopisz jego moduł i rejestrację.
Zachowaj istniejące mapowania oraz znaczenie pól. Nową interpretację
pola udokumentuj jako zmianę wersji schematu.
