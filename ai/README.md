# LocalGarage model server

Runs the models behind LocalGarage's AI search and people features. LocalGarage
talks to it over HTTP, so it can run on the same machine or on another one with
a better GPU. Your photos go only to this server; it never uses the internet.

| Model | Used for | Size | License |
|---|---|---|---|
| [EmbeddingGemma 2](https://huggingface.co/google/embeddinggemma-2) | Search by meaning | 1.5 GB | Apache-2.0 |
| [YuNet](https://huggingface.co/opencv/face_detection_yunet) | Finding faces | 0.2 MB | MIT |
| [SFace](https://huggingface.co/opencv/face_recognition_sface) | Telling faces apart | 39 MB | Apache-2.0 |

## Set up

Linux (x86_64 or ARM) and Apple Silicon Macs:

```bash
sh ai/setup.sh
```

Windows:

```powershell
powershell -ExecutionPolicy Bypass -File ai\setup.ps1
```

| Shell | PowerShell | |
|---|---|---|
| `--serve` | `-Serve` | Start the server when setup is done |
| `--cpu` | `-Cpu` | Use the smaller CPU packages even if there is an NVIDIA GPU |
| `--cuda` | `-Cuda` | Use the NVIDIA packages even if no GPU was found |

You need no Python, account or key beforehand. Setup installs
[uv](https://github.com/astral-sh/uv) into `ai/.tools` and Python packages into
`ai/.venv`, and puts models in the normal Hugging Face cache. Everything is
pinned and checked: uv and the models by SHA-256, packages by the hashes in
`uv.lock`. It then runs the models once to prove they work. Running it again only
does what is missing. To uninstall, delete `ai/.tools` and `ai/.venv`.

After updating LocalGarage, run setup again before starting the server. A new
version can need newer packages, often to fix security problems in them.

Allow about 8 GB of disk space with a GPU, most of it NVIDIA's libraries. GPU use
needs an NVIDIA card with a current driver. Without one, everything runs
on the CPU, more slowly.

## Connect LocalGarage

Setup prints the command that starts the server. Then run `lg serve` with:

```bash
--embedder-url http://127.0.0.1:8081/v1/embeddings --embedder-model google/embeddinggemma-2 \
--embedder-dim 256 --faces-url http://127.0.0.1:8081/v1/faces
```

## On a separate GPU machine

The server only accepts connections from its own machine unless you set an
address and a key. On the GPU machine, with a long random key of your own:

```bash
LG_AI_HOST=0.0.0.0 LG_AI_API_KEY=your-key sh ai/setup.sh --serve
```

On the LocalGarage machine, use the GPU machine's address in both URLs and pass
the key as `LG_EMBEDDER_API_KEY` and `LG_FACES_API_KEY`. The connection is plain
HTTP, so photos and the key can be read on the way. Use it on a network you
trust, or through a VPN or an SSH tunnel. `LG_AI_PORT` changes the port.
