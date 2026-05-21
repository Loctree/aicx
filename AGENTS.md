<!-- loctree-doctrine: v1 -->
## **LOCTREE + AICX + VIBECRAFTED — ZŁOTE RUNO**

> **Loctree first, brak doubt. Grep = potwierdzony hak.**

Strukturalna percepcja PRZED każdym sięgnięciem po `grep`/`awk`/`sed`/
`find`/`Read+offset`. Plus aicx jako historia intencji, vibecrafted jako
dyscyplina dowodu. Trio jest kanonem.

**Reguła operacyjna:**

- Pierwszy ruch przy każdym strukturalnym pytaniu (kto importuje X,
  gdzie żyje symbol Y, co pęknie po edycji Z, blast radius, struktura
  katalogu A) → `loctree-mcp` tool (`context` / `slice` / `impact` /
  `find` / `focus` / `follow`).
- Każde sięgnięcie po `grep`/`awk`/`sed`/`find` na rzeczy która
  **powinna być** loctree-side = **hak**. Zapisz wpis do rejestru błędów
  (`.loctree/loctree-fail.md`).
- "Doubt" w wyborze tool = anti-pattern. Albo loctree to znajdzie,
  albo nie umie i wtedy hak + fallback.
- Nie przypisuj projektowi zasad, których nie ma w dokumentacji.
- `loctree-mcp` niedostępne? Użyj `loct` cli, ale napisz 'haka'
   sygnalizującego ten problem.

**Lokalizacja pliku ze zgłoszeniami Loctree:**

- Pisz **na końcu** pliku `.loctree/loctree-fail.md`
- Nie twórz na nowo, nie nadpisuj - to plik przeznaczony do appendowania. 
- Nie musisz czytać istniejących wpisów. Jeśli Twój hak jest zgłoszony
  kolejny raz to sygnał o jego trafności, a nie powielanie.

**Dlaczego:** Regularne zgłaszanie błędów pomaga poprawiać Loctree.

<!-- /loctree-doctrine -->

# aicx — Repo Guidelines

<!-- Per-repo, agent-agnostic instructions. Edit below this line. -->
<!-- The doctrine block above is operator-managed via                -->
<!-- ~/.claude/scripts/loctree_doctrine_scan.sh and should not be    -->
<!-- edited inline — use --revert + re-apply to refresh it.          -->

_Seeded 2026-05-14 by `loctree_doctrine_scan.sh --seed`._

## Bug-fix workflow

Przed otworzeniem nowego fixa:

1. Sprawdź, czy problem został już zgłoszony.
2. Przejrzyj wcześniejsze poprawki podobnych błędów.
   Zwróć uwagę na powtarzające się przyczyny.
   Ten sam błąd może pojawić się w innym miejscu (np. wykrywanie repozytorium,
   substring match na user input, `as` cast na user-provided integer, plik
   istniejący ≠ kompilowany w bin crate, …).
3. Loctree-first dla strukturalnych pytań (patrz doctrine block wyżej).

Po zamknięciu fixa:

1. Opisz objawy, przyczynę, poprawkę i testy.
2. Zaktualizuj status zgłoszenia i opisz, co pozostało do zrobienia.
3. Poważne incydenty wymagają osobnego opisu i analizy przyczyn.
4. Opisz zmiany widoczne dla użytkowników w `CHANGELOG.md`.
