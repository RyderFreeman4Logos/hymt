# Android model host with Termux

Use [llama.cpp's Android and Termux instructions](https://github.com/ggml-org/llama.cpp/blob/master/docs/android.md) to install or build `llama-server`. Verify [the model and endpoint](small-model.md), then measure speed and memory on the phone. Use a supported client host and authenticated private connection if the caller is elsewhere.

For automatic startup, install the [termux-services supervisor](https://github.com/termux/termux-services) with `pkg install termux-services` and restart the shell. With the user's agreement, create `$PREFIX/var/service/hymt-small` and place a `down` marker there to keep it stopped while you create the service. Save the following as its executable `run` file, substituting the paths from the foreground test.

```sh
#!/data/data/com.termux/files/usr/bin/sh
exec "/absolute/path/to/llama-server" --model "/absolute/path/to/Hy-MT3-1.8B-Q4_K_M.gguf" \
  --alias hy-mt3-1.8b-q4_k_m --host 127.0.0.1 --port 8418 --ctx-size 2048 \
  --parallel 1 --n-gpu-layers 0 --threads 4 >> "$HOME/hymt-small.log" 2>&1
```

With the foreground process stopped, use `sv-enable hymt-small` and `sv status hymt-small`. Check HTTP health and the model alias as in [Linux](linux.md). Use `sv restart hymt-small` to apply a verified replacement script with the user's agreement.

Install [Termux:Boot](https://github.com/termux/termux-boot#how-to-use) from the same signing source as Termux, open it once, and add its [start-services script](https://github.com/termux/termux-boot#examples) under `~/.termux/boot/` if one does not already exist. Confirm the service and endpoint after reboot and after idle time. Android may stop background processes. Only change wake or battery settings with the user's agreement. Disable startup with `sv-disable hymt-small`. An agent working on iOS can use an endpoint on another host.
