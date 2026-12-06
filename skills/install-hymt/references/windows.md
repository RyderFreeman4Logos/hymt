# Windows startup with WSL 2

Use [WSL 2 with systemd](https://learn.microsoft.com/en-us/windows/wsl/systemd). Install the client and server in the same distribution. Verify the [foreground test](small-model.md), then enable the [Linux unit](linux.md) and check HTTP health from WSL.

With the user's agreement, set up a Windows Task Scheduler task under the Windows account that owns the distribution. Trigger at sign-in. Use program `wsl.exe` and arguments `-d Ubuntu -- /usr/bin/sleep infinity`. Replace `Ubuntu` with the exact name from `wsl.exe --list --verbose`. The foreground process keeps WSL running while systemd starts the enabled unit. Disable the task time limit and prevent multiple instances. Check any battery conditions that can stop the task.

Run the task once and check the distribution, systemd unit, and endpoint. Repeat after reboot and sign-in. To remove startup, disable and stop the Windows task and disable the unit in WSL. Pre-login operation needs a separate administrator-approved configuration and boot test.
