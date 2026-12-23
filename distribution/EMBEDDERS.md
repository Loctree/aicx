# Selecting a local embedding model

The CLI package and model weights are distributed separately. Select a
profile during installation or point AICX at a local GGUF file. A build
with native embedding support can read weights from that file or the
Hugging Face cache.

The installer's profile picker writes `~/.aicx/embedder.toml`. An explicit
`AICX_EMBEDDER_CONFIG` overrides default configuration discovery.

Suggested file shape:

```toml
[native_embedder]
backend = "gguf"
profile = "base"
repo = "mradermacher/F2LLM-v2-0.6B-GGUF"
filename = "F2LLM-v2-0.6B.Q4_K_M.gguf"
prefer_embedded = false
max_length = 512
```

Available native profiles:

| Profile | Repository | GGUF file | Dimensions | Approx. download |
|---|---|---|---:|---:|
| `base` | `mradermacher/F2LLM-v2-0.6B-GGUF` | `F2LLM-v2-0.6B.Q4_K_M.gguf` | 1024 | ~397 MB |
| `dev` | `mradermacher/F2LLM-v2-1.7B-GGUF` | `F2LLM-v2-1.7B.Q4_K_M.gguf` | 2048 | ~1.1 GB |
| `premium` | `mradermacher/F2LLM-v2-1.7B-GGUF` | `F2LLM-v2-1.7B.Q6_K.gguf` | 2048 | ~1.4 GB |
| `large` (`4b`) | `Codefuse-AI/F2LLM-v2-4B-GGUF` | `F2LLM-v2-4B.Q4_K_M.gguf` | 2560 | ~2.5 GB |
| `max` (`8b`) | `Codefuse-AI/F2LLM-v2-8B-GGUF` | `F2LLM-v2-8B.Q4_K_M.gguf` | 4096 | ~4.9 GB |

Choose one profile when installing. The example below selects the 8B
Max profile. Use `--with-embeddings=4b` for the 4B Large profile.

```bash
AICX_INSTALL_MODE=release bash install.sh --with-embeddings=max
```

The selection saves configuration. Downloading weights is a separate
step. Rebuild the semantic index after changing the model or dimension.

Optional explicit path:

```toml
[native_embedder]
backend = "gguf"
path = "/absolute/path/to/model.gguf"
prefer_embedded = false
```

See [native embeddings](../docs/EMBEDDINGS.md) for configuration
precedence, model downloads, supported features and verification.
