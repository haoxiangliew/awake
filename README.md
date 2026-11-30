# awake

Keep a Mac or Linux computer awake, even with the lid closed.

> [!WARNING]
> A laptop with its lid closed or in a bag can overheat. By default, awake stops after 30 minutes
> on battery power, below 20% charge, when the system reports that the computer has been too hot for
> 5 minutes, or when it reports that the computer is overheating.
> Use it at your own risk. Its authors aren't responsible for damage to your computer.

## Synopsis

```sh
awake [-b PERCENT] [-t DURATION] [-u DURATION] [--hot DURATION | --ignore-heat]
awake --restore
```

awake blocks system sleep, including sleep on lid close, and runs in the foreground. It stops on a
signal, at a limit, or when the computer is too hot. When it stops, it re-enables sleep.

On macOS, run it with `sudo`. On Linux, a local session needs no root.

## Install

```sh
nix profile install github:haoxiangliew/awake
nix run github:haoxiangliew/awake -- -t 1h
```

The flake builds for Apple silicon Macs and for x86_64 and aarch64 Linux. In a NixOS, nix-darwin or
Home Manager configuration, add the flake as an input and install
`inputs.awake.packages.${system}.default`.

Without Nix, build it with Cargo and Rust 1.91 or newer. The binary is `target/release/awake`.

```sh
git clone https://github.com/haoxiangliew/awake
cd awake
cargo build --release
```

## Options

| Option                          | Default | Effect                                                    |
| ------------------------------- | ------- | --------------------------------------------------------- |
| `-b`, `--min-battery <PERCENT>` | `20`    | Stop below this charge while the battery may be draining. |
| `-t`, `--timeout <DURATION>`    | none    | Stop after this long.                                     |
| `-u`, `--unplugged <DURATION>`  | `30m`   | Stop after this long on battery power. `off` disables it. |
| `--hot <DURATION>`              | `5m`    | Stop after the computer has been too hot for this long.   |
| `--ignore-heat`                 |         | Keep running when the computer is too hot or overheats.   |
| `--restore`                     |         | Re-enable sleep after awake was killed. See [macOS].      |
| `-h`, `--help`                  |         | Print help.                                               |
| `-V`, `--version`               |         | Print the version.                                        |

`PERCENT` is 1 to 100, with or without `%`. `DURATION` is a number with a unit, such as `45m`, `1h`
or `2h30m`, and is longer than zero.

`--hot` and `--ignore-heat` exclude each other. `--restore` takes no other option.

## Examples

```sh
awake                 # until Ctrl-C, or on battery power below 20% or after 30m
awake -t 2h30m        # also stop after 2½ hours
awake -b 40 -t 45m    # stop below 40% on battery power, or after 45 minutes
awake -u off          # run on battery power until the battery limit
awake --hot 15m       # stop after about 15 minutes too hot
```

## Stopping

awake stops and re-enables sleep on the first of these.

| Cause       | When                                                                                      |
| ----------- | ----------------------------------------------------------------------------------------- |
| Signal      | Ctrl-C, `Ctrl-\`, Ctrl-Z, SIGTTIN, SIGTERM, SIGHUP, SIGUSR1, SIGUSR2 or SIGALRM           |
| Time        | `--timeout` has passed.                                                                   |
| Low battery | The charge is below `--min-battery` and the battery may be draining.                      |
| Unplugged   | The computer has run on battery power for `--unplugged` without a break.                  |
| Too hot     | The system has slowed the computer down for `--hot`.                                      |
| Overheating | The system reports that slowing the computer down isn't enough. This stops awake at once. |

awake checks the battery and the heat every 30 seconds. `--unplugged` and `--hot` can stop it up to
a minute late, because one check sees the count start and another sees it end. Overheating can stop
it up to 30 seconds late.

Closing the terminal sends SIGHUP, which stops awake even under `nohup`. To keep it running, start
it in `tmux` or `screen`.

### Battery

The battery may be draining on battery power, on a charger too weak to hold the charge, and on a
power source awake can't identify. awake won't start below `--min-battery` then. On AC or UPS
power, `--min-battery` doesn't apply.

`--unplugged` counts only battery power. Plugging in restarts the count, even with a weak charger.
The count doesn't run on a power source awake can't identify.

### Heat

| Heat        | macOS thermal pressure | Linux                                                                        |
| ----------- | ---------------------- | ---------------------------------------------------------------------------- |
| Too hot     | `Heavy`                | a thermal zone at a `passive` trip point, or the embedded controller's limit |
| Overheating | `Trapping`, `Sleeping` | a thermal zone at a `hot` or `critical` trip point                           |

Too hot is common under load or with the lid closed, so awake stops only after `--hot`. The count
starts over once the computer has been cooler for a minute. awake starts while the computer is too
hot, but not while it is overheating.

awake stops only for heat that the system reports. The start message names what it watches.

| The system reports      | awake stops for                                                   |
| ----------------------- | ----------------------------------------------------------------- |
| both limits             | too hot and overheating                                           |
| only when it slows down | too hot                                                           |
| only when it overheats  | overheating, and awake says that it can't tell when it is too hot |
| neither                 | neither, and awake says that heat doesn't stop it                 |

If a limit that awake watches disappears while it runs, awake stops with an error.

## macOS

awake sets the system-wide `pmset -a disablesleep 1`, which needs root.

```sh
sudo awake
```

The setting outlives the process that sets it. A guard process sets it back once awake exits, even
if awake is killed with SIGKILL. If the guard is killed too, sleep stays disabled until you run
`sudo awake --restore`.

Only one awake runs at a time. It holds `/var/run/awake.lock`.

If sleep was already disabled when awake started, awake says so and still re-enables sleep when it
stops.

With sleep disabled, a closed lid can leave the built-in display on. awake looks at the lid every 5
seconds and turns the display off when the lid is closed and no external display is in use.

awake reads the battery with `pmset`, the heat with `powermetrics`, the lid with `ioreg` and the
displays with `system_profiler`.

## Linux

awake holds a systemd-logind inhibitor lock through `systemd-inhibit`. The lock blocks sleep, idle
actions and the lid switch. It ends when awake exits, even if awake is killed, so `--restore` has
nothing to do.

An active local session needs no root. Other sessions, such as SSH, need `sudo awake`. Some
distributions, such as Ubuntu, limit the `PATH` of sudo. There, run `sudo "$(command -v awake)"`.

GNOME and KDE honor the lock, but check that closing the lid doesn't suspend before you rely on it.

awake reads the battery from `/sys/class/power_supply`. It reads the heat from `/sys/class/thermal`
and, on computers with a ChromeOS-style embedded controller such as Framework laptops, from the
`cros_ec` sensors in `/sys/class/hwmon`.

[macOS]: #macos
