# Run a local MCP server

Use `aicx serve` for a client that starts the server over standard input
and output. To share one local port between the dashboard and MCP, run

```sh
aicx serve --transport http --host 127.0.0.1 --port 8080
```

Open `http://127.0.0.1:8080/` in a browser. Configure the MCP client with
`http://127.0.0.1:8080/mcp`. Check `aicx serve --help` for access options.
