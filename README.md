# victory-lean

A compatibility layer that runs an Xbox Series title on PC from a dump the user supplies, here under Wine and
vkd3d-proton on Linux. Fork of [VIctory](https://github.com/Marvisak/VIctory) through
[fxceless/victory-fork](https://github.com/fxceless/victory-fork). Contains no game files.

Local working copy: there are no experiment switches. The settings the best build ran with are fixed in the code.
The rewrite of the graphics core is planned in [docs/REWRITE-PLAN.md](docs/REWRITE-PLAN.md).

## Build

```sh
~/Projects/gamelab/build-victory.sh <checkout> <name> diag   # Windows target via clang-cl + xwin
```

## Run

```sh
gamelab queue add --wait run victory-linux <run> <seconds> --build <name> --config LEAN3 [--desk --say]
```

Console profile from the command line: Series X (default) renders the scene at 1920x1080 and outputs 2560x1440;
`--console series-s` runs the stock image.

Environment that remains: `VICTORY_GAME_DIR`, `VICTORY_CACHE_DIR`, `VICTORY_DATA_DIR` (paths);
`VICTORY_CAPTURE`, `VICTORY_CAPTURE_FRAMES`, `VICTORY_KEYS`, `VICTORY_KEYS_FILE`, `VICTORY_PROFILE`,
`VICTORY_RECORD` (test tools).

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE) and [docs/asset-policy.md](docs/asset-policy.md).
