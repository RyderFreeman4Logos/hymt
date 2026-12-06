# Run Hy-MT3 1.8B Q4

Get `llama-server` from [upstream releases](https://github.com/ggml-org/llama.cpp/releases), a trusted package manager, or the [upstream build guide](https://github.com/ggml-org/llama.cpp/blob/master/docs/build.md). The pinned [Tencent GGUF](https://huggingface.co/tencent/Hy-MT3-1.8B-GGUF/tree/02969629feae5b30a9c084179517a5de188f8862) is 1.35 GB on disk. Runtime memory also covers context, buffers, and the OS. Start with one slot and measure actual memory, speed, and translation quality on the intended host.

```sh
model_dir="$HOME/.local/share/hymt/models/02969629feae5b30a9c084179517a5de188f8862"
model=Hy-MT3-1.8B-Q4_K_M.gguf
mkdir -p "$model_dir"
(
  cd "$model_dir" || exit 1
  curl -fL --retry 2 -C - -o "$model.part" \
    "https://huggingface.co/tencent/Hy-MT3-1.8B-GGUF/resolve/02969629feae5b30a9c084179517a5de188f8862/$model" &&
  printf '%s  %s\n' 'bae6e591103654ff43ef0de7d1492f6e6df1f955505f6bb2cc52e86fc399a942' "$model.part" |
    shasum -a 256 -c - &&
  mv "$model.part" "$model"
)
```

Reuse a verified copy if one exists. On Linux or Termux, `sha256sum -c -` can replace `shasum -a 256 -c -`. If verification fails, stop and inspect the download.

```sh
llama-server --model "$model_dir/$model" --alias hy-mt3-1.8b-q4_k_m \
  --host 127.0.0.1 --port 8418 --ctx-size 2048 --parallel 1 --n-gpu-layers 0 --threads 4
```

Check readiness and the alias from a second terminal. If port 8418 is taken, substitute the same free port throughout.

```sh
curl -fsS http://127.0.0.1:8418/health
curl -fsS http://127.0.0.1:8418/v1/models
```

Merge these values into the client config. Clear the old endpoint API key for this unauthenticated loopback service. If `backend.per_request_context` is already set, make it agree with the 2048-token slot. The generic profile uses conservative approximate budgeting. If existing strict checks reject it, ask before changing those checks or choose a compatible endpoint.

```toml
[endpoint]
url = "http://127.0.0.1:8418/v1"
api_key = ""
model = "hy-mt3-1.8b-q4_k_m"
profile = "generic"
backend = "llama_cpp"

[backend]
total_context = 2048
parallel_slots = 1

[translation]
max_output_tokens = 512
max_source_tokens_per_segment = 192
concurrency = 1
```

Run [the two client checks](client.md) and a short sample of the user's workload before configuring startup.
