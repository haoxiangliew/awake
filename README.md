# awake

Keep a Mac or Linux computer awake, even with the lid closed.

> [!WARNING]
> A laptop with its lid closed or in a bag can overheat. Use awake at your own risk. Its authors
> aren't responsible for damage to your computer.

## Synopsis

```sh
awake [-b PERCENT] [-d PERCENT] [-t DURATION] [-u DURATION] [--hot DURATION | --ignore-heat]
      [--display]
awake --resume STATE
awake --restore
```

## Description

awake blocks system sleep, including sleep on lid close. It runs in the foreground until a signal
or a limit stops it, then re-enables sleep and exits.

On macOS, awake runs itself as root through `sudo`, which asks for your password. Linux needs
systemd-logind, and root only outside a local session.

## Install

```sh
nix profile install github:haoxiangliew/awake
```

The flake builds for Apple silicon Macs and for x86_64 and aarch64 Linux. Its package is
`packages.${system}.default`.

Without Nix, run `cargo build --release` with Rust 1.91 or newer. The binary is
`target/release/awake`.

## Options

| Option                        | Default | Effect                                                                        |
| ----------------------------- | ------- | ----------------------------------------------------------------------------- |
| `-b`, `--min-battery PERCENT` | `20`    | Stop below this charge while the battery may be draining.                     |
| `-d`, `--max-drain PERCENT`   | `20`    | Stop once the battery has drained this much. `off` disables it.               |
| `-t`, `--timeout DURATION`    | none    | Stop after this long.                                                         |
| `-u`, `--unplugged DURATION`  | `30m`   | Stop after this long on battery power with the lid closed. `off` disables it. |
| `--hot DURATION`              | `5m`    | Stop after this long too hot, while no display is in use.                     |
| `--ignore-heat`               |         | Don't stop for heat.                                                          |
| `--display`                   |         | Keep the display on too. Press `d` while awake runs to switch.                |
| `--resume STATE`              |         | Start with the limits in `STATE`. A [terminal](#resume) runs this.            |
| `--restore`                   |         | Re-enable sleep after awake was killed. Only [macOS](#macos) needs it.        |
| `-h`, `--help`                |         | Print help.                                                                   |
| `-V`, `--version`             |         | Print the version.                                                            |

`PERCENT` is 1 to 100, with or without `%`. `DURATION` is a number with a unit, such as `45m` or
`2h30m`, and is longer than zero.

## Examples

```sh
awake                 # until Ctrl-C or a default limit
awake -t 2h30m        # also stop after 2½ hours
awake -b 40 -t 45m    # stop below 40% on battery power, or after 45 minutes
awake -d off -u off   # run on battery power until the battery limit
awake --hot 15m       # stop after 15 minutes too hot
awake --display       # keep the display on too
```

## Display

`--display` keeps the display on while awake runs. Press `d` to switch it. The key works while
awake is the foreground job and its standard input is a terminal.

With `--display`, awake exits with an error if the display can't stay on. A `d` key that fails
only prints a warning.

## Resume

In a terminal with the
[Program Resume Protocol](https://www.superlogical.com/rex/docs/build/program-resume), such as Rex,
awake comes back after the terminal restarts. The terminal runs `awake --resume STATE`, such as
`awake --resume b66_doff_t3960_u1800_h300_soff`. `STATE` holds the limits and how far each count
has run, so the resumed awake stops at the same charge, and its `--timeout`, `--unplugged` and
`--hot` counts carry on.

awake doesn't come back once it has stopped, unless SIGHUP or SIGTERM stopped it, which is how a
terminal ends it.

On macOS, the resumed awake asks for your password again. An awake that you start with
`sudo awake` isn't resumed.

Rex resumes only commands that a rule trusts. Add this to `~/.config/rex/init.lua`:

```lua
rex.set("resume.trust.awake", { command = { "awake", "--resume", rex.match.id } })
```

If you start awake by a path, name that absolute path in the rule in place of `"awake"`.

## Stopping

awake stops on the first of these. It checks the limits every 30 seconds, so it can stop up to a
minute late.

| Cause       | When                                                                          |
| ----------- | ----------------------------------------------------------------------------- |
| Signal      | Ctrl-C, `Ctrl-\`, Ctrl-Z, SIGTTIN, SIGTERM, SIGHUP, SIGUSR1, SIGUSR2, SIGALRM |
| Time        | `--timeout` has passed.                                                       |
| Low battery | The charge is below `--min-battery` and the battery may be draining.          |
| Drained     | The charge is `--max-drain` below the charge at the start.                    |
| Unplugged   | The computer has been on battery power with the lid closed for `--unplugged`. |
| Too hot     | The system has slowed the computer down for `--hot`.                          |
| Overheating | The system reports that slowing the computer down isn't enough.               |

Heat counts only while no [display is in use](#heat).

Closing the terminal sends SIGHUP, which stops awake even under `nohup`. To keep it running, start
it in `tmux` or `screen`.

### Battery

The battery may be draining on battery power, on a charger too weak to hold the charge, and on a
power source awake can't identify. awake won't start below `--min-battery` then.

`--max-drain` counts from the charge at the start, only while the battery may be draining.
Charging doesn't restart it.

Opening the lid or plugging in restarts the `--unplugged` count. The count never runs on a power
source awake can't identify, or on a computer without a lid.

### Heat

| Heat        | macOS thermal pressure | Linux                                                                        |
| ----------- | ---------------------- | ---------------------------------------------------------------------------- |
| Too hot     | `Heavy`                | a thermal zone at a `passive` trip point, or a `cros_ec` sensor at its limit |
| Overheating | `Trapping`, `Sleeping` | a thermal zone at a `hot` or `critical` trip point                           |

Heat counts only while the lid is closed and no external display is connected. A sleeping display
counts as connected, and on Linux so does a docking station. awake doesn't watch heat on a computer
without a lid.

The `--hot` count starts over once the computer has been cooler for a minute, or a display is in
use. awake won't start while overheating with no display in use.

awake stops only for the limits that the system reports. Its start message names them. If one
disappears while awake runs, awake exits with an error.

## macOS

awake sets `pmset -a disablesleep 1`, a system-wide setting that outlives the process. A guard
process sets it back when awake exits, even on SIGKILL. If the guard is killed too, run
`awake --restore`.

awake re-enables sleep when it stops, even if sleep was already disabled when it started.

Only one awake runs at a time. It holds `/var/run/awake.lock`.

awake turns the display off when the lid is closed and no external display is in use, even with
`--display`.

`--display` runs `caffeinate -d`.

awake runs as two processes: the one you start, and one that runs as root. If the first ends, the
second stops at its next check.

## Linux

awake holds a systemd-logind inhibitor lock, which blocks sleep and the lid switch. The lock ends
with the process. `--display` takes a second lock, for idle actions. Not every desktop keeps the
screen on for it.

A local session needs no root. Other sessions, such as SSH, need `sudo awake`. Where sudo limits
`PATH`, as on Ubuntu, run `sudo "$(command -v awake)"`.

awake looks for a lid switch in `/sys/class/input`. It runs `systemd-inhibit` and `busctl`, from
`/run/current-system/sw/bin`, `/usr/bin` or `/bin`.

GNOME and KDE honor the lock, but check that closing the lid doesn't suspend before you rely on it.
