# Lokalny serwer MCP

Polecenie `aicx serve` domyślnie używa standardowego wejścia i wyjścia.
Aby udostępnić panel i MCP na jednym porcie na tym komputerze, uruchom

```sh
aicx serve --transport http --host 127.0.0.1 --port 8080
```

Otwórz `http://127.0.0.1:8080/` w przeglądarce. W kliencie MCP podaj
`http://127.0.0.1:8080/mcp`. Sprawdź opcje dostępu w `aicx serve --help`.
