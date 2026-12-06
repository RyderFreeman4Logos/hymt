# macOS startup with launchd

Obtain llama.cpp from [upstream releases](https://github.com/ggml-org/llama.cpp/releases) or a trusted package manager such as the [Homebrew llama.cpp formula](https://formulae.brew.sh/formula/llama.cpp). Verify the [foreground server](small-model.md) and both translation directions.

For startup at login, save the following as `~/Library/LaunchAgents/local.hymt.small.plist`. Replace both paths with the absolute paths from the successful test and XML-escape them if needed. Keep a rollback copy of any prior job and run `plutil -lint` on the candidate.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>local.hymt.small</string>
  <key>ProgramArguments</key><array>
    <string>/absolute/path/to/llama-server</string>
    <string>--model</string><string>/absolute/path/to/Hy-MT3-1.8B-Q4_K_M.gguf</string>
    <string>--alias</string><string>hy-mt3-1.8b-q4_k_m</string>
    <string>--host</string><string>127.0.0.1</string>
    <string>--port</string><string>8418</string>
    <string>--ctx-size</string><string>2048</string>
    <string>--parallel</string><string>1</string>
    <string>--n-gpu-layers</string><string>0</string>
    <string>--threads</string><string>4</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict></plist>
```

Stop the foreground process. If the same job is already loaded, unload it with `launchctl bootout "gui/$(id -u)/local.hymt.small"`. Then run `launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/local.hymt.small.plist"` and check `launchctl print "gui/$(id -u)/local.hymt.small"`. Use the bounded HTTP health check from the [Linux reference](linux.md) and confirm the model alias. Verify again after reboot and sign-in.

For boot before login, work with the administrator on a system LaunchDaemon. Its `UserName` should be a dedicated unprivileged account, with an administrator-owned plist and executable and a model it can read. Verify after reboot.
