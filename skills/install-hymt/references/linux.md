# Linux startup with systemd

Run the [foreground test](small-model.md) first. Save this example as `~/.config/systemd/user/hymt-small.service` with the actual absolute executable and verified model paths. Stage edits before replacing an existing unit and retain a rollback copy.

```ini
[Unit]
Description=Hy-MT3 1.8B translation endpoint

[Service]
ExecStart="/absolute/path/to/llama-server" --model "/absolute/path/to/Hy-MT3-1.8B-Q4_K_M.gguf" --alias hy-mt3-1.8b-q4_k_m --host 127.0.0.1 --port 8418 --ctx-size 2048 --parallel 1 --n-gpu-layers 0 --threads 4
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
```

Stop the foreground test before activating the unit.

```sh
systemd-analyze --user verify "$HOME/.config/systemd/user/hymt-small.service"
systemctl --user daemon-reload
systemctl --user enable hymt-small.service
systemctl --user restart hymt-small.service
systemctl --user is-enabled hymt-small.service
systemctl --user is-active hymt-small.service
curl -fsS --retry 30 --retry-connrefused --retry-delay 1 --retry-max-time 60 --max-time 3 \
  http://127.0.0.1:8418/health
curl -fsS http://127.0.0.1:8418/v1/models
```

Confirm that `/v1/models` advertises `hy-mt3-1.8b-q4_k_m`. For startup before login, get consent for `loginctl enable-linger "$(id -un)"`. Check `loginctl show-user "$(id -un)" -p Linger` and verify the endpoint after an agreed reboot. Inspect `journalctl --user -u hymt-small.service -n 50` for failures. Stop startup with `systemctl --user disable --now hymt-small.service` and restore any previous unit if needed.
