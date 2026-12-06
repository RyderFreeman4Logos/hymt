---
name: install-hymt
description: Install and verify the hymt translation CLI, connect to an existing endpoint, or run a small local Hy-MT3 model and make it start automatically.
---

# Install hymt

1. Ask which machine should run the model and whether the user already has a suitable endpoint. Check available RAM, storage, and package managers on that machine. The machine running the CLI can be different from the model host.
2. Follow [client installation and endpoint configuration](references/client.md). If the user already has a working endpoint, verify two short, non-sensitive translations and finish.
3. If the user needs an endpoint, try the [1.8B quantized model](references/small-model.md) in the foreground. Measure whether the host can run it and whether the user accepts its translation quality and speed. For a dedicated, supported 7B deployment, see the [existing deployment guide](https://github.com/RyderFreeman4Logos/hymt/blob/main/README.md#hy-mt3-7b-deployment).
4. Offer automatic startup after the foreground test works. Use [Linux](references/linux.md), [macOS](references/macos.md), [Windows with WSL 2](references/windows.md), or [Android with Termux](references/android.md). Verify startup at the next boot or login with the user's agreement.

Keep endpoint credentials private and bind a new server to loopback. For another machine, use a user-approved private connection with authentication. If no suitable endpoint is available, report that automatic translation is unavailable and continue with original-language artifacts when the calling application supports them.
