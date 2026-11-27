# awake

> [!WARNING]
> A laptop with its lid closed or in a bag can overheat. By default, awake stops after 30 minutes
> on battery power, below 20% charge, or when the system reports that the computer is too hot.
> Use it at your own risk. Its authors aren't responsible for damage to your computer.

Keep a Mac or Linux computer awake, even with the lid closed, until Ctrl-C, a time limit, or a low
battery.

```sh
awake                 # until Ctrl-C, or on battery power below 20% or after 30m
awake -t 2h30m        # also stop after 2½ hours
awake -b 40 -t 45m    # stop below 40% on battery power, or after 45 minutes
awake -u off          # run on battery power until the battery limit
```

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

Some Linux distributions, such as Ubuntu, limit the `PATH` of sudo. There, run
`sudo "$(command -v awake)"`.

## Options

| Option                          | Effect                                                       |
| ------------------------------- | ------------------------------------------------------------ |
| `-b`, `--min-battery <PERCENT>` | Stop below this charge on battery power. The default is 20%. |
| `-t`, `--timeout <DURATION>`    | Stop after this long.                                        |
| `-u`, `--unplugged <DURATION>`  | Stop after this long on battery power. The default is 30m.   |
| `--ignore-heat`                 | Keep running when the computer gets too hot.                 |
| `--restore`                     | Re-enable sleep after awake was killed. Only macOS needs it. |

Durations look like `45m`, `1h` or `2h30m`. `--unplugged off` removes that limit.

## Stopping

awake stops and re-enables sleep on any of these:

- Ctrl-C, `Ctrl-\`, Ctrl-Z, SIGTTIN, SIGTERM, SIGHUP, SIGUSR1, SIGUSR2 or SIGALRM
- the `--timeout`
- battery power below `--min-battery`, or for longer than `--unplugged`
- the system reporting that the computer is too hot

It refuses to start below `--min-battery` or when the computer is too hot. If the system reports no
thermal limits, awake says so and heat doesn't stop it.

awake checks the power source and heat every 30 seconds, so `--unplugged` can stop it up to a
minute late.

Closing the terminal stops awake, even under `nohup`. To keep it running, start it in `tmux` or
`screen`.

## macOS

awake needs root to change the system-wide `pmset disablesleep` setting.

```sh
sudo awake
```

Only one awake runs at a time. If awake is killed, a guard process re-enables sleep. If the guard is
killed too, run `sudo awake --restore`. awake re-enables sleep when it stops, even if sleep was
disabled before it started.

While the lid is closed and no external display is in use, awake turns the display off.

## Linux

awake holds a systemd-logind lock that ends when it exits. A local session needs no root. Over SSH,
run `sudo awake`.

GNOME and KDE honor the lock, but check that closing the lid doesn't suspend before you rely on it.

If the battery doesn't say whether it is charging and no charger is listed, `--unplugged` has no
effect.
