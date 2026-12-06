# Install and configure the CLI

Check `hymt --version` and reuse a suitable binary. The [documented native build](https://github.com/RyderFreeman4Logos/hymt/blob/main/README.md#install) is Linux x86_64. Follow it inside WSL 2 on Windows. A native macOS build is a candidate until its local smoke tests pass. The Android reference covers the model server.

Build from the chosen revision with stable Rust and the host C toolchain. Verify the staged executable before installing it on the caller's PATH.

```sh
git clone https://github.com/RyderFreeman4Logos/hymt.git
cd hymt
git rev-parse HEAD
stage=$(mktemp -d)
cargo install --locked --path crates/hymt-cli --no-default-features --root "$stage"
"$stage/bin/hymt" --version
```

Omit `--no-default-features` if the user wants hymt's own Telegram bot. Use the user's package manager or stage under a temporary name in the destination directory before renaming into place. Verify the binary as the account that will call it.

Run `hymt config path` to locate the file and initialize it with private permissions on first use. Merge fields into that file, normally `~/.config/hymt/config.toml`. For an existing service, use its [endpoint settings](https://github.com/RyderFreeman4Logos/hymt/blob/main/README.md#configure-the-endpoint), exact model alias, and actual context and slot limits. Preserve unrelated settings and keep endpoint credentials private. Use the [1.8B settings](small-model.md) only for the small model.

```sh
printf 'The sky is blue.\n' | hymt --yes --no-stream --no-cache -l zh
printf '天空是蓝色的。\n' | hymt --yes --no-stream --no-cache -l en
```

Check the meaning in each direction. An error, unchanged input, or source text marked pending fails the smoke test.
