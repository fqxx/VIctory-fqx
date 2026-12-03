# VIctory-fqx

A test build of [VIctory-Neo](https://github.com/KyleS98/VIctory-Neo) with local changes, shared so
friends can try it and report back. It is not an official release of Neo. Neo's own README, with the
full background, measurements and credits, is kept at [docs/NEO-README.md](docs/NEO-README.md).

## What is different from Neo

- **Darner ports, on by default** (`VICTORY_DARNER_SET=1`): `SEND_BESIDE`, `SNAP_BESIDE`,
  `COMING_AT_SUBMIT`, `WAIT_SHARE`, `HEAP_TWIN`. These cut the submitting thread's preparation time.
  In one clean idle pair with DLSS Performance, the frame rate went from 25.0 to 29.1. More runs are
  still needed to confirm it.
- **Heat and heap twin**: `crates/victory-gpu/src/heat.rs`, `heap_twin.rs`.
- **Changes to xmem and the submit path**: `victory-hle` xmem, `host/send.rs`.
- **Lua addon** (`addons/victory-lua`, `scripts/lua`): an in-game Lua console with an overlay. Point
  `VICTORY_LUA` at the `scripts\lua` folder to use it.
- **Live light-estimate sliders in the F1 menu**: light estimate, fog cap, alpha, shade and
  reflection hold change while you play.
- **Shadow fixes**: shadow rays count as occluded without the ray-tracing structures (port of
  8e53c2c5). Together with DLSS this removes the blocky shadows.
- **Memory**: idle reclaim, scratch at landing and fetch shrink (functional part of 1b4b6cd4).
- **Sand fix** (216bca96) and an optional reflection filter (`VICTORY_REFLECT_SMOOTH`).
- **NVIDIA float forms** (`VICTORY_HOST_FLOAT=23`, Neo e23accf9 port). This changes the shader
  cache key, so the shaders are built again once.
- **Defaults** follow the setup that played best here: `VICTORY_DARNER_SET=1`,
  `VICTORY_RAYMISS_KEEP=1`, `VICTORY_WATER_LIGHT=0`, `VICTORY_HOST_FLOAT=23`. The light estimate
  stays at 0.8 and the reflection estimate is on. DLSS defaults to Quality and frame generation is off.

## Quick start

You need Windows 10 or 11, a Direct3D 12 card with mesh shaders (tested on an NVIDIA RTX 4070 Ti
SUPER), 32 GB of RAM, an SSD, and **your own dump** of the game. No game files are included.

1. Download `victory.exe` from the [latest release](https://github.com/fqxx/VIctory-fqx/releases),
   or build it: `cargo build --release --locked -p victory`.
2. Once: run `Get-NVIDIA-DLSS.cmd` (NVIDIA) or `Get-AMD-FSR.cmd` (AMD) to fetch the upscaler files
   from the vendor's GitHub.
3. Start the game with `Play-VIctory.cmd` (set `VICTORY_GAME_DIR` to your dump folder; extra
   options pass through, e.g. `Play-VIctory.cmd --dlss performance`), or directly with `play`.
   Always start through `play`: a `run` start skips this fork's defaults, and F1's
   **SAVE AND RESTART NOW** then cannot restart the game:

   ```powershell
   target\release\victory.exe play "D:\MyDump\game_scarlett_master.exe" --res 1440 --dlss performance
   ```

4. Press **F1** in game for the menu: resolution, DLSS mode, frame generation, light estimate and
   more. Most items apply on the next start.

The first run compiles shaders and can stutter. `--preload` builds them ahead of time, which takes
15 to 20 minutes once.

## Known issues

- **Ghosting in the evening** on glass reflections and under-car shadows. Frame generation at a low
  base frame rate is the first suspect: try **FRAME GEN off** in F1. The cause has not been
  confirmed yet.
- The first start after a fresh shader cache can run out of memory. Start it again.
- See Neo's list of open problems in [docs/NEO-README.md](docs/NEO-README.md).

## Reporting

Open an issue with your GPU, RAM, the F1 settings you used, and the log from the `logs` folder next
to your game home. Say where in the game it happened.

## Credits and license

All of the base work is VIctory and VIctory-Neo by their authors. The ported pieces name their
sources in the commit messages and code comments. GPL-3.0-or-later; see [LICENSE](LICENSE).
Much of this code was written with AI assistance (Claude Code).
