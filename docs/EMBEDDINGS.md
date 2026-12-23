# Native embeddings

To include semantic matches in search, configure an embedding model and run
`aicx index --semantic`. A native GGUF model requires a build with
`native-embedder` and a local model file. Installing the standard CLI does
not download model weights. See the [indexing guide](semantic-memory.md)
for migration and reuse.

## Rust library

Use `crates/aicx-embeddings` in a Rust application to load a configured
embedding engine.

```rust
use aicx_embeddings::{EmbeddingConfig, EmbeddingEngine};

let mut engine = EmbeddingEngine::with_config(EmbeddingConfig::from_env())?;
let vector = engine.embed("hello local retrieval")?;
```

Core API:

- `LocalEmbeddingProvider` — provider interface.
- `EmbeddingEngine` — backend-hiding runtime wrapper.
- `EmbeddingConfig` — env/config-driven model selection.
- `EmbeddingModelInfo` — model id, backend, dimension, profile, source.

## Backend

The production backend is GGUF through `llama-cpp-2`.

Runtime details:

- llama.cpp runs with embeddings enabled
- pooling is explicit `Mean`
- attention is explicit `NonCausal`
- vectors are L2-normalized before returning
- models are loaded from an explicit `.gguf` path or from the local HF cache
- the crate never downloads from the network at runtime

## Profiles

| Profile | Model file | Dim | Approx download | Role |
|---|---:|---:|---:|---|
| `base` | `F2LLM-v2-0.6B.Q4_K_M.gguf` | 1024 | ~397 MB | portable default |
| `dev` | `F2LLM-v2-1.7B.Q4_K_M.gguf` | 2048 | ~1.1 GB | workstation tier |
| `premium` | `F2LLM-v2-1.7B.Q6_K.gguf` | 2048 | ~1.4 GB | stronger local tier |
| `large` (`4b`) | `F2LLM-v2-4B.Q4_K_M.gguf` | 2560 | ~2.5 GB | large local model |
| `max` (`8b`) | `F2LLM-v2-8B.Q4_K_M.gguf` | 4096 | ~4.9 GB | maximum local model |

Default repos:

```text
base:    mradermacher/F2LLM-v2-0.6B-GGUF
dev:     mradermacher/F2LLM-v2-1.7B-GGUF
premium: mradermacher/F2LLM-v2-1.7B-GGUF
large:   Codefuse-AI/F2LLM-v2-4B-GGUF
max:     Codefuse-AI/F2LLM-v2-8B-GGUF
```

`large`, `pro`, `4b`, `4B`, and `f2llm-4b` select `EmbeddingProfile::Large` (`F2LLM-v2-4B-Q4_K_M`, 2560d).
`max`, `ultra`, `8b`, `8B`, and `f2llm-8b` select `EmbeddingProfile::Max` (`F2LLM-v2-8B-Q4_K_M`, 4096d).
The loaded runtime identity continues to name the actual repository/file or explicit local path.

The old MiniLM/Harrier/fp16 config values are treated as legacy. If a stale
`~/.aicx/embedder.toml` still points at one of those repos without an explicit
GGUF filename, the resolver falls back to the selected F2LLM GGUF profile
instead of trying to load an incompatible safetensors snapshot as GGUF.

## Feature Flags

The default workspace build includes the native and cloud embedders.
The Windows release includes only the cloud backend. The macOS and Linux
releases also support local GGUF files.

Feature mapping:

- `native-embedder` — enables `aicx-embeddings/gguf`
- `native-embedder-metal` — enables the crate's Metal feature for macOS builds
- `native-embedder-openmp` — enables OpenMP when the target has a known-good toolchain

The `llama-cpp-2` dependency uses
`default-features = false` to avoid accidental OpenMP/linker surprises in the
portable path.

## Config

Use the `[native_embedder]` section of your AICX configuration.
The installer can also write `~/.aicx/embedder.toml`.

Recommended shape:

```toml
[native_embedder]
backend = "gguf"
profile = "base"
repo = "mradermacher/F2LLM-v2-0.6B-GGUF"
filename = "F2LLM-v2-0.6B.Q4_K_M.gguf"
prefer_embedded = false
max_length = 512
```

Explicit local file:

```toml
[native_embedder]
backend = "gguf"
path = "/absolute/path/to/F2LLM-v2-0.6B.Q4_K_M.gguf"
max_length = 512
```

Resolution order:

1. `AICX_EMBEDDER_PATH`
2. `AICX_EMBEDDER_REPO` + `AICX_EMBEDDER_FILENAME`
3. `AICX_EMBEDDER_CONFIG`
4. `$AICX_HOME/config.toml` or `[storage].home`/`config.toml`
5. `$AICX_HOME/embedder.toml` or `[storage].home`/`embedder.toml`
6. bootstrap `~/.aicx/config.toml`
7. bootstrap `~/.aicx/embedder.toml`
8. profile defaults

Persistent AICX root relocation:

```toml
[storage]
# `AICX_HOME` env still wins for one-shot commands.
# Use an absolute path or ~/...
home = "~/aicx"
```

When `AICX_HOME` is unset, AICX reads `~/.aicx/config.toml` to discover `[storage].home`. The catalog, cached extracts and search
index are stored under that directory. The default generation pointer is
`~/.aicx/indexed/_all/hybrid/CURRENT`.

To select a home during installation, choose one of the following.

```bash
AICX_INSTALL_MODE=release bash install.sh --pick-home
AICX_INSTALL_MODE=release bash install.sh --aicx-home="$HOME/.aicx"
```

Useful env vars:

| Variable | Effect |
|---|---|
| `AICX_EMBEDDER_CONFIG` | explicit config file |
| `AICX_EMBEDDER_PROFILE` | `base`, `dev`, `premium`, `large` (`4b`), or `max` (`8b`) |
| `AICX_EMBEDDER_PATH` | explicit `.gguf` file or directory |
| `AICX_EMBEDDER_REPO` | HF repo override |
| `AICX_EMBEDDER_FILENAME` | exact GGUF file in the repo |
| `AICX_EMBEDDER_MAX_LENGTH` | max tokens per text |
| `AICX_EMBEDDER_THREADS` | llama.cpp thread count |
| `AICX_EMBEDDER_GPU_LAYERS` | optional GPU offload count |
| `AICX_HF_CACHE` | extra HF cache base to search first |

`AICX_RUNTIME_PROFILE` is accepted as a compatibility alias for profile
selection, but prefer `AICX_EMBEDDER_PROFILE` for new AICX-native flows.

## Hydration

Install does not silently download a model.

Interactive picker:

```bash
AICX_INSTALL_MODE=release bash install.sh --pick-embedder
# Non-interactive profile selection (model download remains explicit):
AICX_INSTALL_MODE=release bash install.sh --with-embeddings=max
# For the smaller 4B model, select --with-embeddings=large instead.
```

To download weights with the Hugging Face CLI, run only the command for
your selected profile.

```bash
hf download mradermacher/F2LLM-v2-0.6B-GGUF F2LLM-v2-0.6B.Q4_K_M.gguf
hf download mradermacher/F2LLM-v2-1.7B-GGUF F2LLM-v2-1.7B.Q4_K_M.gguf
hf download mradermacher/F2LLM-v2-1.7B-GGUF F2LLM-v2-1.7B.Q6_K.gguf
hf download Codefuse-AI/F2LLM-v2-4B-GGUF F2LLM-v2-4B.Q4_K_M.gguf
hf download Codefuse-AI/F2LLM-v2-8B-GGUF F2LLM-v2-8B.Q4_K_M.gguf
```

Changing models or vector dimensions requires rebuilding the semantic
index. Large uses 2,560 dimensions and Max uses 4,096.

Lookup paths:

- `AICX_HF_CACHE`
- `HUGGINGFACE_HUB_CACHE`
- `HF_HUB_CACHE`
- `HF_HOME/hub`
- `~/.cache/huggingface/hub`
- `~/.aicx/embeddings`
- `~/.aicx/embeddings/hub`

## Published files

`<AICX_HOME>/indexed/_all/hybrid/CURRENT` identifies the active generation.
The generation directory contains the Tantivy index and `manifest.json`.
When semantic indexing is enabled, it also contains `dense.exact_mmap_v1.bin`.
Use `aicx index status` to inspect readiness. See the
[home layout](AICX_HOME_LAYOUT.md) for retention and recovery.

## Testing

```bash
cargo test -p aicx-embeddings
cargo test -p aicx-embeddings --features gguf
cargo test -p aicx --features native-embedder --test native_embedder
```

The integration test self-skips when the configured GGUF model is not present
in the local cache, so the command is safe on clean CI runners.
